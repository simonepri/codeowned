use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use assert_cmd::Command as CargoCmd;
use serde_json::{json, Value};
use tempfile::TempDir;

#[derive(Default)]
struct MockState {
    branch_protected: bool,
    /// `owners.toml` on the default branch.
    default_config: Option<String>,
    base_tip_sha: String,
    pr_number: u64,
    pr_author: String,
    pr_base_ref: String,
    pr_base_sha: String,
    pr_head_ref: String,
    pr_head_sha: String,
    extra_prs: Vec<Value>,
    pr_reviews: HashMap<u64, Vec<Value>>,
    protected_branches: HashMap<String, bool>,
    branch_tips: HashMap<String, String>,
    commit_pulls_override: Option<Vec<Value>>,
    pr_head_sha_on_reread: Option<String>,
    pr_base_sha_on_reread: Option<String>,
    pr_base_ref_on_reread: Option<String>,
    pr_draft: bool,
    requested_reviewers: Vec<String>,
    requested_teams: Vec<String>,
    reviews: Vec<Value>,
    /// Queue of activity responses; pops from front on each call until 1 remains.
    activity_responses: Vec<Option<Vec<Value>>>,
    write_collaborators: Vec<String>,
    teams: HashMap<String, Vec<String>>,
    /// Events from the PR timeline where its base branch changed.
    base_changes: Vec<Value>,
    /// Push history of branches other than the PR's own, newest first.
    branch_activity: HashMap<String, Vec<Value>>,
    comments: Vec<Value>,
    token_user: Option<String>,
    reject_comment_patch: bool,
    next_link_header: Option<String>,
    requests: Vec<(String, String)>,
    posted_statuses: Vec<Value>,
    posted_review_requests: Vec<Value>,
    next_comment_id: u64,
}

struct MockGitHub {
    base_url: String,
    state: Arc<Mutex<MockState>>,
}

impl MockGitHub {
    fn start(repo_dir: &Path, initial: MockState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = Arc::new(Mutex::new(initial));

        let st = Arc::clone(&state);
        let repo_path = repo_dir.to_path_buf();

        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let st = Arc::clone(&st);
                let repo_path = repo_path.clone();
                thread::spawn(move || {
                    handle_connection(&mut stream, &st, &repo_path);
                });
            }
        });

        Self { base_url, state }
    }
}

fn handle_connection(
    stream: &mut std::net::TcpStream,
    state: &Arc<Mutex<MockState>>,
    repo_dir: &Path,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let full_path = parts[1];
    let path = full_path.split('?').next().unwrap_or(full_path);

    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body_bytes);
    }
    let body_str = String::from_utf8_lossy(&body_bytes).to_string();

    let (status, resp_json, extra_header) =
        route_request(method, path, full_path, &body_str, state, repo_dir);
    let resp_body = match resp_json {
        Value::String(text) => text,
        other => other.to_string(),
    };
    let link_hdr = extra_header
        .map(|link| format!("Link: {link}\r\n"))
        .unwrap_or_default();
    let reply = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{link_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(reply.as_bytes());
}

fn route_request(
    method: &str,
    path: &str,
    full_path: &str,
    body: &str,
    state: &Arc<Mutex<MockState>>,
    repo_dir: &Path,
) -> (u16, Value, Option<String>) {
    let mut st = state.lock().unwrap();
    st.requests
        .push((method.to_string(), full_path.to_string()));

    if method == "GET" && path == "/user" {
        return match &st.token_user {
            Some(login) => (200, json!({ "login": login }), None),
            None => (
                403,
                json!({ "message": "Resource not accessible by integration" }),
                None,
            ),
        };
    }

    if method == "GET"
        && path.starts_with("/repos/my-org/repo/commits/")
        && path.ends_with("/pulls")
    {
        if let Some(override_prs) = &st.commit_pulls_override {
            return (200, Value::Array(override_prs.clone()), None);
        }
        let sha = path
            .trim_start_matches("/repos/my-org/repo/commits/")
            .trim_end_matches("/pulls");
        let mut all = vec![pr_json(&st, st.pr_number, &st.pr_head_sha, &st.pr_base_sha)];
        all.extend(st.extra_prs.clone());
        let matching: Vec<Value> = all
            .into_iter()
            .filter(|pr| pr["head"]["sha"].as_str() == Some(sha))
            .collect();
        return (200, Value::Array(matching), None);
    }

    if method == "GET" && path == format!("/repos/my-org/repo/pulls/{}", st.pr_number) {
        let head_sha = if let Some(new_sha) = st.pr_head_sha_on_reread.take() {
            let old = st.pr_head_sha.clone();
            st.pr_head_sha = new_sha;
            old
        } else {
            st.pr_head_sha.clone()
        };
        let base_sha = if let Some(new_sha) = st.pr_base_sha_on_reread.take() {
            let old = st.pr_base_sha.clone();
            st.pr_base_sha = new_sha;
            old
        } else {
            st.pr_base_sha.clone()
        };
        let reply = pr_json(&st, st.pr_number, &head_sha, &base_sha);
        if let Some(new_ref) = st.pr_base_ref_on_reread.take() {
            st.pr_base_ref = new_ref;
        }
        return (200, reply, None);
    }

    if method == "GET" && path.starts_with("/repos/my-org/repo/pulls/") && !path[26..].contains('/')
    {
        if let Ok(num) = path
            .trim_start_matches("/repos/my-org/repo/pulls/")
            .parse::<u64>()
        {
            if let Some(found) = st
                .extra_prs
                .iter()
                .find(|p| p["number"].as_u64() == Some(num))
            {
                return (200, found.clone(), None);
            }
        }
    }

    if method == "GET"
        && path.starts_with("/repos/my-org/repo/pulls/")
        && path.ends_with("/reviews")
    {
        let num = path
            .trim_start_matches("/repos/my-org/repo/pulls/")
            .trim_end_matches("/reviews")
            .parse::<u64>()
            .unwrap_or(st.pr_number);
        let list = st
            .pr_reviews
            .get(&num)
            .cloned()
            .unwrap_or_else(|| st.reviews.clone());
        return (200, Value::Array(list), None);
    }

    if method == "GET" && path == "/repos/my-org/repo/pulls" {
        let mut list = vec![pr_json(&st, st.pr_number, &st.pr_head_sha, &st.pr_base_sha)];
        list.extend(st.extra_prs.clone());
        return (200, Value::Array(list), None);
    }

    if method == "GET" && path == "/repos/my-org/repo/contents/owners.toml" {
        return match &st.default_config {
            Some(text) => (200, Value::String(text.clone()), None),
            None => (404, json!({ "message": "Not Found" }), None),
        };
    }

    if method == "GET" && path.starts_with("/repos/my-org/repo/branches/") {
        let branch = path.trim_start_matches("/repos/my-org/repo/branches/");
        let protected = st
            .protected_branches
            .get(branch)
            .copied()
            .unwrap_or(st.branch_protected);
        let tip = st
            .branch_tips
            .get(branch)
            .cloned()
            .unwrap_or_else(|| st.base_tip_sha.clone());
        return (
            200,
            json!({
                "protected": protected,
                "commit": { "sha": tip }
            }),
            None,
        );
    }

    if method == "GET" && path.starts_with("/repos/my-org/repo/compare/") {
        let range = path.trim_start_matches("/repos/my-org/repo/compare/");
        if let Some((a, b)) = range.split_once("...") {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo_dir)
                .args(["merge-base", a, b])
                .output()
                .unwrap();
            if !out.status.success() {
                return (404, json!({ "message": "Not Found" }), None);
            }
            let mb = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return (200, json!({ "merge_base_commit": { "sha": mb } }), None);
        }
    }

    if method == "GET" && path == "/repos/my-org/repo/collaborators" {
        let link = st.next_link_header.take();
        let arr: Vec<Value> = st
            .write_collaborators
            .iter()
            .map(|u| json!({ "login": u }))
            .collect();
        return (200, Value::Array(arr), link);
    }

    if method == "POST" && path == "/graphql" {
        let timeline = json!({
            "pageInfo": { "hasPreviousPage": false },
            "nodes": st.base_changes,
        });
        let pr = json!({ "pullRequest": { "timelineItems": timeline } });
        return (200, json!({ "data": { "repository": pr } }), None);
    }

    if method == "GET" && path.ends_with("/activity") {
        for (branch, events) in &st.branch_activity {
            if full_path.contains(&format!("refs%2Fheads%2F{branch}&")) {
                return (200, json!(events), None);
            }
        }
        let next = if st.activity_responses.len() > 1 {
            st.activity_responses.remove(0)
        } else {
            st.activity_responses.first().cloned().unwrap_or(None)
        };
        return match next {
            Some(events) => (200, Value::Array(events), None),
            None => (403, json!({ "message": "Forbidden" }), None),
        };
    }

    if method == "GET" && path.starts_with("/orgs/") && path.ends_with("/members") {
        let trimmed = path.trim_start_matches("/orgs/");
        let org = trimmed.split('/').next().unwrap_or("");
        let slug = trimmed.split('/').nth(2).unwrap_or("");
        let key = format!("{org}/{slug}").to_ascii_lowercase();
        return match st.teams.get(&key) {
            Some(members) => {
                let arr: Vec<Value> = members.iter().map(|m| json!({ "login": m })).collect();
                (200, Value::Array(arr), None)
            }
            None => (403, json!({ "message": "team unreadable" }), None),
        };
    }

    if method == "POST" && path.starts_with("/repos/my-org/repo/statuses/") {
        let payload: Value = serde_json::from_str(body).unwrap();
        st.posted_statuses.push(payload);
        return (201, json!({ "id": 1 }), None);
    }

    if method == "GET"
        && path.starts_with("/repos/my-org/repo/issues/")
        && path.ends_with("/comments")
    {
        let num = path
            .trim_start_matches("/repos/my-org/repo/issues/")
            .trim_end_matches("/comments")
            .parse::<u64>()
            .ok();
        let filtered: Vec<Value> = st
            .comments
            .iter()
            .filter(|c| {
                c.get("issue_number")
                    .and_then(Value::as_u64)
                    .is_none_or(|n| Some(n) == num)
            })
            .cloned()
            .collect();
        return (200, Value::Array(filtered), None);
    }

    if method == "POST"
        && path.starts_with("/repos/my-org/repo/issues/")
        && path.ends_with("/comments")
    {
        let issue_number = path
            .trim_start_matches("/repos/my-org/repo/issues/")
            .trim_end_matches("/comments")
            .parse::<u64>()
            .unwrap_or(st.pr_number);
        let payload: Value = serde_json::from_str(body).unwrap();
        st.next_comment_id += 1;
        let id = st.next_comment_id;
        let user_login = st
            .token_user
            .clone()
            .unwrap_or_else(|| "codeowned[bot]".to_string());
        let app_field = if st.token_user.is_none() {
            json!({ "id": 99 })
        } else {
            Value::Null
        };
        let comment = json!({
            "id": id,
            "issue_number": issue_number,
            "body": payload["body"],
            "user": { "login": user_login },
            "performed_via_github_app": app_field,
        });
        st.comments.push(comment.clone());
        return (201, comment, None);
    }

    if method == "PATCH" && path.starts_with("/repos/my-org/repo/issues/comments/") {
        if st.reject_comment_patch {
            return (403, json!({ "message": "Forbidden" }), None);
        }
        let id: u64 = path
            .trim_start_matches("/repos/my-org/repo/issues/comments/")
            .parse()
            .unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        for c in &mut st.comments {
            if c["id"].as_u64() == Some(id) {
                c["body"] = payload["body"].clone();
                return (200, c.clone(), None);
            }
        }
        return (404, json!({ "message": "Not Found" }), None);
    }

    if method == "POST"
        && path.starts_with("/repos/my-org/repo/pulls/")
        && path.ends_with("/requested_reviewers")
    {
        let pr = path
            .trim_start_matches("/repos/my-org/repo/pulls/")
            .trim_end_matches("/requested_reviewers")
            .parse::<u64>()
            .unwrap_or(st.pr_number);
        let mut payload: Value = serde_json::from_str(body).unwrap();
        payload["pr"] = json!(pr);
        st.posted_review_requests.push(payload.clone());
        if let Some(arr) = payload["reviewers"].as_array() {
            for r in arr {
                if let Some(s) = r.as_str() {
                    st.requested_reviewers.push(s.to_string());
                }
            }
        }
        if let Some(arr) = payload["team_reviewers"].as_array() {
            for t in arr {
                if let Some(s) = t.as_str() {
                    st.requested_teams.push(s.to_string());
                }
            }
        }
        return (201, json!({}), None);
    }

    (
        404,
        json!({ "message": format!("unhandled {method} {path}") }),
        None,
    )
}

fn pr_json(st: &MockState, number: u64, head_sha: &str, base_sha: &str) -> Value {
    let requested: Vec<Value> = st
        .requested_reviewers
        .iter()
        .map(|u| json!({ "login": u }))
        .collect();
    let requested_teams: Vec<Value> = st
        .requested_teams
        .iter()
        .map(|t| json!({ "slug": t }))
        .collect();
    json!({
        "number": number,
        "state": "open",
        "draft": st.pr_draft,
        "user": { "login": st.pr_author },
        "head": {
            "ref": st.pr_head_ref,
            "sha": head_sha,
            "repo": { "full_name": "my-org/repo" }
        },
        "base": {
            "ref": st.pr_base_ref,
            "sha": base_sha,
            "repo": { "full_name": "my-org/repo", "default_branch": "main" }
        },
        "requested_reviewers": requested,
        "requested_teams": requested_teams
    })
}

struct TestRepo {
    _root: TempDir,
    server_url: String,
    path: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let path = root.path().join("my-org/repo.git");
        fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "dev@example.com"]);
        git(&path, &["config", "user.name", "Dev"]);
        git(&path, &["config", "uploadpack.allowFilter", "true"]);
        git(&path, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let server_url = format!("file://{}", root.path().display());
        Self {
            _root: root,
            server_url,
            path,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn commit(&self, msg: &str) -> String {
        git(&self.path, &["add", "-A"]);
        git(&self.path, &["commit", "-m", msg]);
        git(&self.path, &["rev-parse", "HEAD"])
    }

    fn checkout_new(&self, branch: &str) {
        git(&self.path, &["checkout", "-b", branch]);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn activity_by(actor: &str, head_sha: &str) -> Vec<Value> {
    vec![json!({
        "actor": { "login": actor },
        "after": head_sha,
        "activity_type": "branch_creation"
    })]
}

fn base_state(base_sha: &str, head_sha: &str, collabs: &[&str]) -> MockState {
    MockState {
        branch_protected: true,
        base_tip_sha: base_sha.into(),
        pr_number: 42,
        pr_author: "author".into(),
        pr_base_ref: "main".into(),
        pr_base_sha: base_sha.into(),
        pr_head_ref: "feature".into(),
        pr_head_sha: head_sha.into(),
        activity_responses: vec![Some(activity_by("author", head_sha))],
        write_collaborators: collabs.iter().map(|s| (*s).to_string()).collect(),
        token_user: Some("codeowned-bot".into()),
        ..Default::default()
    }
}

fn run_check(repo: &TestRepo, api_url: &str, pr: u64, out: &Path) -> std::process::Output {
    CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .args(["check", "--repo", "my-org/repo", "--pr", &pr.to_string()])
        .env("GITHUB_TOKEN", "test-token")
        .env("GITHUB_API_URL", api_url)
        .env("GITHUB_SERVER_URL", &repo.server_url)
        .env("GITHUB_OUTPUT", out)
        .output()
        .unwrap()
}

#[test]
fn blocked_then_approved_updates_comment_in_place() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root\n");
    repo.write("src/billing/OWNERS", "@alice\n");
    repo.write("src/billing/a.rs", "fn a() {}\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("src/billing/a.rs", "fn a() { let _ = 1; }\n");
    let head_sha = repo.commit("pr");

    let mock = MockGitHub::start(
        &repo.path,
        base_state(&base_sha, &head_sha, &["author", "alice", "root"]),
    );
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    let r1 = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(
        r1.status.success(),
        "{}",
        String::from_utf8_lossy(&r1.stderr)
    );
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.posted_statuses.len(), 2);
        assert_eq!(st.posted_statuses[1]["state"], "pending");
        assert_eq!(
            st.posted_statuses[1]["description"],
            "1 of 1 file still needs an owner's approval"
        );
        assert_eq!(st.comments.len(), 1);
        assert_eq!(st.posted_review_requests[0]["reviewers"], json!(["alice"]));
    }

    mock.state.lock().unwrap().reviews.push(json!({
        "user": { "login": "alice" },
        "state": "APPROVED",
        "commit_id": head_sha
    }));
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    let outputs = fs::read_to_string(&gh_out).unwrap();
    assert!(outputs.contains("verdict=approved"));
    assert!(
        outputs.contains(&format!("head-sha={head_sha}")),
        "{outputs}"
    );
    let st = mock.state.lock().unwrap();
    assert_eq!(st.comments.len(), 1);
    assert_eq!(st.posted_statuses.last().unwrap()["state"], "success");
    assert_eq!(
        st.posted_statuses.last().unwrap()["description"],
        "Approved by owners"
    );
}

#[test]
fn force_push_after_other_pusher_disables_self_approval() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    git(&repo.path, &["config", "user.name", "alice"]);
    git(&repo.path, &["config", "user.email", "alice@example.com"]);
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("forged");

    let mut state = base_state(&base_sha, &head_sha, &["alice", "mallory"]);
    state.pr_author = "alice".into();
    // Alice force-pushed `head_sha`, but earlier Mallory pushed `old_sha` before branch_creation.
    state.activity_responses = vec![Some(vec![
        json!({ "actor": { "login": "alice" }, "after": head_sha, "activity_type": "force_push" }),
        json!({ "actor": { "login": "mallory" }, "after": "1111111111111111111111111111111111111111", "activity_type": "push" }),
        json!({ "actor": { "login": "alice" }, "after": "2222222222222222222222222222222222222222", "activity_type": "branch_creation" }),
    ])];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
    assert!(mock.state.lock().unwrap().comments[0]["body"]
        .as_str()
        .unwrap()
        .contains("mallory"));
}

#[test]
fn activity_lag_retries_until_head_appears() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["alice"]);
    state.pr_author = "alice".into();
    state.activity_responses = vec![
        Some(vec![]), // First poll lags
        Some(activity_by("alice", &head_sha)),
    ];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
}

/// A stack of two PRs: `lower` changes `low.rs` and `shared.rs`, and `feature` builds on it by
/// changing `up.rs` and `shared.rs`. @upper approved `feature` while it pointed at `lower`.
struct Stack {
    repo: TestRepo,
    lower_sha: String,
    approved_sha: String,
}

const SHARED: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n";

impl Stack {
    fn new() -> Self {
        let repo = TestRepo::new();
        repo.write("owners.toml", "reapprove_changed_files = true\n");
        repo.write("OWNERS", "@upper\n");
        repo.write("low.rs", "v1\n");
        repo.write("shared.rs", SHARED);
        repo.write("up.rs", SHARED);
        repo.commit("base");

        repo.checkout_new("lower");
        repo.write("low.rs", "v2\n");
        repo.write("shared.rs", &SHARED.replace("2\n3\n", "2\nlower\n3\n"));
        let lower_sha = repo.commit("lower");

        repo.checkout_new("feature");
        repo.write("up.rs", &SHARED.replace("8\n", "eight\n"));
        let shared = SHARED.replace("2\n3\n", "2\nlower\n3\n");
        repo.write("shared.rs", &shared.replace("14\n", "fourteen\n"));
        let approved_sha = repo.commit("upper");
        Self {
            repo,
            lower_sha,
            approved_sha,
        }
    }

    /// Squashes `lower` into main.
    fn merge_lower(&self) {
        git(&self.repo.path, &["checkout", "main"]);
        git(&self.repo.path, &["merge", "--squash", "lower"]);
        self.repo.commit("squashed lower");
    }

    /// Runs the check after GitHub pointed `feature` at main, and returns the verdict and comment.
    fn check(&self) -> (String, String) {
        let main_sha = git(&self.repo.path, &["rev-parse", "main"]);
        let head_sha = git(&self.repo.path, &["rev-parse", "feature"]);
        let mut state = base_state(&main_sha, &head_sha, &["author", "upper"]);
        state.reviews = vec![json!({
            "user": { "login": "upper" }, "state": "APPROVED", "commit_id": self.approved_sha,
            "submitted_at": "2026-01-02T00:00:00Z"
        })];
        state.base_changes = vec![json!({ "at": "2026-01-03T00:00:00Z", "oldBase": "lower" })];
        let push = |at: &str, kind: &str, after: &str| json!({ "timestamp": at, "activity_type": kind, "after": after });
        let deleted = "0000000000000000000000000000000000000000";
        let history = vec![
            push("2026-01-03T00:00:00Z", "branch_deletion", deleted),
            push("2026-01-01T00:00:00Z", "branch_creation", &self.lower_sha),
        ];
        state.branch_activity.insert("lower".into(), history);
        let mock = MockGitHub::start(&self.repo.path, state);
        let out_dir = TempDir::new().unwrap();
        let gh_out = out_dir.path().join("out");
        let run = run_check(&self.repo, &mock.base_url, 42, &gh_out);
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let st = mock.state.lock().unwrap();
        let comment = st.comments[0]["body"].as_str().unwrap().to_string();
        (fs::read_to_string(&gh_out).unwrap(), comment)
    }
}

#[test]
fn stacked_pr_keeps_its_approval_when_the_lower_pr_is_squashed() {
    let stack = Stack::new();
    stack.merge_lower();
    let (verdict, comment) = stack.check();
    assert!(verdict.contains("verdict=approved"), "{comment}");
    assert!(!comment.contains("low.rs"), "{comment}");
}

#[test]
fn stacked_pr_keeps_its_approval_after_a_rebase_that_makes_the_same_change() {
    let stack = Stack::new();
    stack.merge_lower();
    // Someone else changes another part of a file that the upper PR also changes.
    stack
        .repo
        .write("up.rs", &SHARED.replace("1\n2\n", "zero\n1\n2\n"));
    stack.repo.commit("unrelated");
    let args = ["rebase", "--onto", "main", "lower", "feature"];
    git(&stack.repo.path, &args);
    let (verdict, comment) = stack.check();
    assert!(verdict.contains("verdict=approved"), "{comment}");
}

#[test]
fn stacked_pr_needs_a_new_approval_when_the_rebase_changes_what_it_does() {
    let stack = Stack::new();
    stack.merge_lower();
    let args = ["rebase", "--onto", "main", "lower", "feature"];
    git(&stack.repo.path, &args);
    let up = SHARED.replace("8\n", "something else\n");
    stack.repo.write("up.rs", &up);
    stack.repo.commit("edit");
    let (verdict, comment) = stack.check();
    assert!(verdict.contains("verdict=waiting"), "{comment}");
    assert!(comment.contains("1 of 2 files"), "{comment}");
    assert!(comment.contains("`up.rs` | @upper | None yet, earlier version approved by upper"));
}

#[test]
fn new_base_branch_does_not_extend_an_approval_to_changes_the_reviewer_never_saw() {
    // `lower` was not merged, so its changes are now part of the upper PR.
    let (verdict, comment) = Stack::new().check();
    assert!(verdict.contains("verdict=waiting"), "{comment}");
    assert!(comment.contains("2 of 3 files"), "{comment}");
    assert!(
        comment.contains("`low.rs` | @upper | None yet |"),
        "{comment}"
    );
    assert!(
        comment.contains("`shared.rs` | @upper | None yet, earlier"),
        "{comment}"
    );
}

#[test]
fn files_added_after_approval_leave_new_files_unapproved() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root\n");
    repo.write("a/OWNERS", "@alice\n");
    repo.write("b/OWNERS", "@bob\n");
    repo.write("a/f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("a/f.rs", "v2\n");
    let c1_sha = repo.commit("c1");
    repo.write("b/new.rs", "new\n");
    let c2_sha = repo.commit("c2");

    let mut state = base_state(&base_sha, &c2_sha, &["author", "alice", "bob", "root"]);
    state.reviews = vec![json!({
        "user": { "login": "alice" },
        "state": "APPROVED",
        "commit_id": c1_sha
    })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn renames_require_owners_of_both_old_and_new_paths() {
    let repo = TestRepo::new();
    repo.write("a/OWNERS", "set noparent\n@alice\n@alice2\n");
    repo.write("b/OWNERS", "set noparent\n@bob\n@bob2\n");
    repo.write("a/old.rs", "old\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    git(&repo.path, &["mv", "a/old.rs", "b/moved.rs"]);
    let head_sha = repo.commit("move");

    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "alice", "alice2", "bob", "bob2"],
    );
    state.reviews = vec![json!({
        "user": { "login": "alice" },
        "state": "APPROVED",
        "commit_id": head_sha
    })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    mock.state.lock().unwrap().reviews.push(json!({
        "user": { "login": "bob" },
        "state": "APPROVED",
        "commit_id": head_sha
    }));
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
}

#[test]
fn change_request_after_approval_blocks() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@bob\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "bob"]);
    state.reviews = vec![
        json!({ "user": { "login": "bob" }, "state": "APPROVED", "commit_id": head_sha }),
        json!({ "user": { "login": "bob" }, "state": "CHANGES_REQUESTED", "commit_id": head_sha }),
    ];
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn dismissed_review_blocks() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@bob\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "bob"]);
    state.reviews = vec![
        json!({ "user": { "login": "bob" }, "state": "APPROVED", "commit_id": head_sha }),
        json!({ "user": { "login": "bob" }, "state": "DISMISSED", "commit_id": head_sha }),
    ];
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn lost_write_access_blocks() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@bob\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author"]);
    state.reviews =
        vec![json!({ "user": { "login": "bob" }, "state": "APPROVED", "commit_id": head_sha })];
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn symlinked_owners_fails_with_error_status() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root\n");
    std::os::unix::fs::symlink("OWNERS", repo.path.join("a/OWNERS")).unwrap_or_else(|_| {
        fs::create_dir_all(repo.path.join("a")).unwrap();
        std::os::unix::fs::symlink("../OWNERS", repo.path.join("a/OWNERS")).unwrap();
    });
    repo.write("a/f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("a/f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mock = MockGitHub::start(
        &repo.path,
        base_state(&base_sha, &head_sha, &["author", "root"]),
    );
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    let res = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(!res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));
    assert_eq!(
        mock.state.lock().unwrap().posted_statuses.last().unwrap()["state"],
        "error"
    );
}

#[test]
fn nested_owners_inherits_parent() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("a/OWNERS", "@a_owner\n");
    repo.write("a/b/OWNERS", "@ab1\n@ab2\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("pr_inherit");
    repo.write("a/b/OWNERS", "@ab1\n@ab2\n# edit\n");
    let head_sha = repo.commit("edit");
    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "root1", "root2", "a_owner", "ab1", "ab2"],
    );
    state.reviews =
        vec![json!({ "user": { "login": "a_owner" }, "state": "APPROVED", "commit_id": head_sha })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
}

#[test]
fn nested_owners_with_noparent_blocks_parent() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("a/OWNERS", "@a_owner\n");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n@ab2\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("pr_noparent");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n@ab2\n# edit\n");
    let head_sha = repo.commit("edit");
    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "root1", "root2", "a_owner", "ab1", "ab2"],
    );
    state.reviews =
        vec![json!({ "user": { "login": "a_owner" }, "state": "APPROVED", "commit_id": head_sha })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn editing_shared_import_fails_if_other_files_noparent_drops_below_two() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("owners/SHARED_OWNERS", "@alice\n@bob\n");
    repo.write("sub/OWNERS", "set noparent\nfile:/owners/SHARED_OWNERS\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("owners/SHARED_OWNERS", "@alice\n");
    let head_sha = repo.commit("shrink shared");

    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "root1", "root2", "alice", "bob"],
    );
    state.reviews =
        vec![json!({ "user": { "login": "root1" }, "state": "APPROVED", "commit_id": head_sha })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    let res = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(!res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));
    assert!(mock.state.lock().unwrap().comments[0]["body"]
        .as_str()
        .unwrap()
        .contains("sub/OWNERS"));
}

#[test]
fn teams_requested_as_team_reviewers() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@my-org/backend\n@my-org/frontend\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "team-member"]);
    state
        .teams
        .insert("my-org/backend".into(), vec!["team-member".into()]);
    state
        .teams
        .insert("my-org/frontend".into(), vec!["team-member".into()]);
    state.requested_teams = vec!["frontend".into()];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    let st = mock.state.lock().unwrap();
    assert_eq!(st.posted_review_requests.len(), 1);
    assert_eq!(st.posted_review_requests[0]["reviewers"], json!([]));
    assert_eq!(
        st.posted_review_requests[0]["team_reviewers"],
        json!(["backend"])
    );
}

#[test]
fn existing_commenters_not_rerequested() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n@bob\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice", "bob"]);
    state.reviews =
        vec![json!({ "user": { "login": "alice" }, "state": "COMMENTED", "commit_id": head_sha })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    let st = mock.state.lock().unwrap();
    assert_eq!(st.posted_review_requests.len(), 1);
    assert_eq!(st.posted_review_requests[0]["reviewers"], json!(["bob"]));
}

/// Checks a PR into `branch` and returns the verdict. The PR itself lists every branch.
fn verdict_for_branch(branch: &str, protected: bool, default_config: Option<&str>) -> String {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("owners.toml", "branches = [\"**\"]\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.branch_protected = protected;
    state.pr_base_ref = branch.into();
    state.default_config = default_config.map(str::to_string);
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    let result = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = fs::read_to_string(&gh_out).unwrap();
    let verdict = output
        .lines()
        .find_map(|line| line.strip_prefix("verdict="))
        .unwrap()
        .to_string();
    let posted = !mock.state.lock().unwrap().posted_statuses.is_empty();
    assert_eq!(posted, verdict != "skipped");
    verdict
}

#[test]
fn default_branch_is_always_checked() {
    assert_eq!(verdict_for_branch("main", true, None), "waiting");
    assert_eq!(verdict_for_branch("main", false, None), "waiting");
}

#[test]
fn other_branches_are_checked_only_if_the_default_branch_lists_them() {
    let config = Some("branches = [\"release/*\"]");
    assert_eq!(verdict_for_branch("release/1", true, config), "waiting");
    assert_eq!(verdict_for_branch("release/1/x", true, config), "skipped");
    assert_eq!(verdict_for_branch("feature-base", true, config), "skipped");
    assert_eq!(verdict_for_branch("release/1", true, None), "skipped");
}

#[test]
fn listed_branch_without_protection_is_skipped() {
    let config = Some("branches = [\"release/*\"]");
    assert_eq!(verdict_for_branch("release/evil", false, config), "skipped");
}

#[test]
fn base_sha_move_does_not_skip() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.pr_base_sha_on_reread = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn head_moved_during_evaluation_skipped() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.pr_head_sha_on_reread = Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into());
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=skipped"));
    // Only the early pending status was posted; no verdict status or comment.
    assert_eq!(mock.state.lock().unwrap().posted_statuses.len(), 1);
    assert!(mock.state.lock().unwrap().comments.is_empty());
}

/// Two PRs with the same head commit: 42 waits for approval and 43 is approved.
fn waiting_and_approved_prs(repo: &TestRepo) -> MockState {
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.default_config = Some("branches = [\"release\"]".into());
    state.extra_prs = vec![json!({
        "number": 43,
        "state": "open",
        "draft": false,
        "user": { "login": "author" },
        "head": { "ref": "feature", "sha": head_sha, "repo": { "full_name": "my-org/repo" } },
        "base": { "ref": "release", "sha": base_sha, "repo": { "full_name": "my-org/repo", "default_branch": "main" } },
        "requested_reviewers": [],
        "requested_teams": []
    })];
    let approval = json!({
        "user": { "login": "alice" }, "state": "APPROVED", "commit_id": head_sha,
        "submitted_at": "2026-01-01T00:00:00Z"
    });
    state.pr_reviews.insert(42, vec![]);
    state.pr_reviews.insert(43, vec![approval]);
    state
}

#[test]
fn one_waiting_pr_keeps_the_shared_commit_pending() {
    let repo = TestRepo::new();
    let state = waiting_and_approved_prs(&repo);
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let run = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(run.status.success());
    let output = fs::read_to_string(&gh_out).unwrap();
    assert!(output.contains("verdict=waiting"), "{output}");
    let st = mock.state.lock().unwrap();
    assert_eq!(st.posted_statuses.last().unwrap()["state"], "pending");
    assert_eq!(st.comments.len(), 2);
}

#[test]
fn retargeting_one_of_two_prs_mid_run_never_turns_the_commit_green() {
    let repo = TestRepo::new();
    let mut state = waiting_and_approved_prs(&repo);
    state.pr_base_ref_on_reread = Some("next".into());
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let run = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(run.status.success());
    let output = fs::read_to_string(&gh_out).unwrap();
    assert!(output.contains("verdict=skipped"), "{output}");

    let st = mock.state.lock().unwrap();
    assert_eq!(st.posted_statuses.len(), 1);
    assert_eq!(st.posted_statuses[0]["state"], "pending");
    assert!(st.comments.is_empty());
}

#[test]
fn thousands_of_owners_files_are_downloaded_together() {
    let repo = TestRepo::new();
    for folder in 0..4000 {
        repo.write(&format!("{folder}/OWNERS"), &format!("@owner{folder}\n"));
    }
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mock = MockGitHub::start(&repo.path, base_state(&base_sha, &head_sha, &["author"]));
    let out_dir = TempDir::new().unwrap();
    let trace = out_dir.path().join("trace");
    CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .args(["check", "--repo", "my-org/repo", "--pr", "42"])
        .env("GITHUB_TOKEN", "test-token")
        .env("GITHUB_API_URL", &mock.base_url)
        .env("GITHUB_SERVER_URL", &repo.server_url)
        .env("GIT_TRACE", &trace)
        .assert()
        .success();
    let trace = fs::read_to_string(trace).unwrap();
    let downloads = trace.matches("built-in: git fetch").count();
    assert_eq!(downloads, 2, "one for commits and one for files");
}

#[test]
fn owners_file_that_is_not_utf8_fails_the_check() {
    let repo = TestRepo::new();
    fs::write(repo.path.join("OWNERS"), b"@alice\n# caf\xe9\n").unwrap();
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let run = run_check(&repo, &mock.base_url, 42, &out_dir.path().join("out"));
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("OWNERS: invalid UTF-8"), "{stderr}");
}

#[test]
fn posts_the_verdict_before_comments_and_review_requests() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mock = MockGitHub::start(
        &repo.path,
        base_state(&base_sha, &head_sha, &["author", "alice"]),
    );
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let run = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(run.status.success());

    let st = mock.state.lock().unwrap();
    let posts: Vec<&str> = st
        .requests
        .iter()
        .filter(|(method, _)| method == "POST")
        .map(|(_, url)| url.rsplit('/').next().unwrap())
        .collect();
    let sha = head_sha.as_str();
    assert_eq!(posts, [sha, sha, "comments", "requested_reviewers"]);
}

#[test]
fn workflow_run_checks_all_matching_open_prs() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mock = MockGitHub::start(
        &repo.path,
        base_state(&base_sha, &head_sha, &["author", "alice"]),
    );
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let event_file = out_dir.path().join("event.json");
    fs::write(
        &event_file,
        json!({
            "repository": { "full_name": "my-org/repo" },
            "workflow_run": {
                "head_branch": "feature",
                "head_sha": head_sha,
                "head_repository": { "full_name": "someone/fork" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let wr_res = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .args(["check"])
        .env("GITHUB_TOKEN", "test-token")
        .env("GITHUB_API_URL", &mock.base_url)
        .env("GITHUB_SERVER_URL", &repo.server_url)
        .env("GITHUB_EVENT_NAME", "workflow_run")
        .env("GITHUB_EVENT_PATH", &event_file)
        .env("GITHUB_OUTPUT", &gh_out)
        .output()
        .unwrap();
    assert!(
        wr_res.status.success(),
        "{}",
        String::from_utf8_lossy(&wr_res.stderr)
    );
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn same_head_sha_on_two_protected_branches_evaluates_all_and_combines_status() {
    let repo = TestRepo::new();
    repo.write("f.rs", "v1\n");
    let ancestor = repo.commit("ancestor");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    git(&repo.path, &["checkout", "main"]);
    repo.write("OWNERS", "@alice\n");
    let main_sha = repo.commit("main owners");

    git(&repo.path, &["checkout", "-b", "release", &ancestor]);
    repo.write("OWNERS", "@bob\n");
    let rel_sha = repo.commit("release owners");

    let mut state = base_state(&main_sha, &head_sha, &["author", "alice", "bob"]);
    state.protected_branches.insert("main".into(), true);
    state.protected_branches.insert("release".into(), true);
    state.default_config = Some("branches = [\"release\"]".into());
    state.branch_tips.insert("main".into(), main_sha.clone());
    state.branch_tips.insert("release".into(), rel_sha.clone());
    state.pr_reviews.insert(
        42,
        vec![json!({ "user": { "login": "alice" }, "state": "APPROVED", "commit_id": head_sha })],
    );
    state.pr_reviews.insert(43, vec![]);
    state.default_config = Some("branches = [\"release\"]".into());
    state.extra_prs = vec![json!({
        "number": 43,
        "state": "open",
        "draft": false,
        "user": { "login": "author" },
        "head": { "ref": "feature", "sha": head_sha, "repo": { "full_name": "my-org/repo" } },
        "base": { "ref": "release", "sha": rel_sha, "repo": { "full_name": "my-org/repo", "default_branch": "main" } },
        "requested_reviewers": [],
        "requested_teams": []
    })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let res = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    let st = mock.state.lock().unwrap();
    assert_eq!(st.posted_statuses.len(), 2);
    assert_eq!(st.posted_statuses[1]["state"], "pending");
    let pr42_comment = st
        .comments
        .iter()
        .find(|c| c["issue_number"] == 42)
        .unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    let pr43_comment = st
        .comments
        .iter()
        .find(|c| c["issue_number"] == 43)
        .unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        pr42_comment.contains("Approved by owners"),
        "{pr42_comment}"
    );
    assert!(pr43_comment.contains("still needs"), "{pr43_comment}");
    assert!(st
        .posted_review_requests
        .iter()
        .any(|req| req["pr"] == 43 && req["reviewers"] == json!(["bob"])));
}

#[test]
fn multi_pr_error_in_one_pr_still_comments_others_and_posts_error_status() {
    let repo = TestRepo::new();
    repo.write("f.rs", "v1\n");
    let ancestor = repo.commit("ancestor");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    git(&repo.path, &["checkout", "main"]);
    repo.write("OWNERS", "@alice\n");
    let main_sha = repo.commit("main owners");

    git(&repo.path, &["checkout", "-b", "release", &ancestor]);
    repo.write("OWNERS", "invalid syntax here\n");
    let rel_sha = repo.commit("bad release owners");

    let mut state = base_state(&main_sha, &head_sha, &["author", "alice"]);
    state.protected_branches.insert("main".into(), true);
    state.protected_branches.insert("release".into(), true);
    state.default_config = Some("branches = [\"release\"]".into());
    state.branch_tips.insert("main".into(), main_sha.clone());
    state.branch_tips.insert("release".into(), rel_sha.clone());
    state.extra_prs = vec![json!({
        "number": 43,
        "state": "open",
        "draft": false,
        "user": { "login": "author" },
        "head": { "ref": "feature", "sha": head_sha, "repo": { "full_name": "my-org/repo" } },
        "base": { "ref": "release", "sha": rel_sha, "repo": { "full_name": "my-org/repo", "default_branch": "main" } },
        "requested_reviewers": [],
        "requested_teams": []
    })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let res = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(!res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));

    let st = mock.state.lock().unwrap();
    assert_eq!(st.posted_statuses.last().unwrap()["state"], "error");
    assert!(st.comments.iter().any(|c| c["issue_number"] == 42));
    assert!(st.comments.iter().any(|c| c["issue_number"] == 43));
}

#[test]
fn stacked_and_closed_prs_ignored_and_fork_pr_fallback_works() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.commit_pulls_override = Some(vec![
        json!({
            "number": 99,
            "state": "open",
            "draft": false,
            "user": { "login": "author" },
            "head": { "ref": "stack", "sha": "cccccccccccccccccccccccccccccccccccccccc", "repo": { "full_name": "my-org/repo" } },
            "base": { "ref": "main", "sha": base_sha, "repo": { "full_name": "my-org/repo", "default_branch": "main" } },
            "requested_reviewers": [],
            "requested_teams": []
        }),
        json!({
            "number": 100,
            "state": "closed",
            "draft": false,
            "user": { "login": "author" },
            "head": { "ref": "closed", "sha": head_sha, "repo": { "full_name": "my-org/repo" } },
            "base": { "ref": "main", "sha": base_sha, "repo": { "full_name": "my-org/repo", "default_branch": "main" } },
            "requested_reviewers": [],
            "requested_teams": []
        }),
    ]);

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let event_file = out_dir.path().join("event.json");
    fs::write(
        &event_file,
        json!({
            "repository": { "full_name": "my-org/repo" },
            "workflow_run": {
                "head_branch": "feature",
                "head_sha": head_sha,
                "head_repository": { "full_name": "someone/fork" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let wr_res = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .args(["check"])
        .env("GITHUB_TOKEN", "test-token")
        .env("GITHUB_API_URL", &mock.base_url)
        .env("GITHUB_SERVER_URL", &repo.server_url)
        .env("GITHUB_EVENT_NAME", "workflow_run")
        .env("GITHUB_EVENT_PATH", &event_file)
        .env("GITHUB_OUTPUT", &gh_out)
        .output()
        .unwrap();
    assert!(
        wr_res.status.success(),
        "{}",
        String::from_utf8_lossy(&wr_res.stderr)
    );
    let st = mock.state.lock().unwrap();
    assert_eq!(st.comments.len(), 1);
    assert_eq!(st.comments[0]["issue_number"], 42);
}

#[test]
fn external_pagination_link_header_rejected() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.next_link_header = Some("<http://127.0.0.1:9/steal-token>; rel=\"next\"".into());

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let res = run_check(&repo, &mock.base_url, 42, &gh_out);
    assert!(!res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));
    assert_eq!(
        mock.state.lock().unwrap().posted_statuses.last().unwrap()["state"],
        "error"
    );
}

#[test]
fn skips_activity_fetch_when_author_cannot_own_and_uses_per_page_compare() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let state = base_state(&base_sha, &head_sha, &["outsider", "alice"]);
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    let st = mock.state.lock().unwrap();
    assert!(!st.requests.iter().any(|(_, url)| url.contains("/activity")));
    assert!(st
        .requests
        .iter()
        .any(|(_, url)| url.contains("/compare/") && url.contains("per_page=1&page=2")));

    let repo2 = TestRepo::new();
    repo2.write("OWNERS", "@my-org/devs\n");
    repo2.write("f.rs", "v1\n");
    let base2 = repo2.commit("base");
    repo2.checkout_new("feature");
    repo2.write("f.rs", "v2\n");
    let head2 = repo2.commit("pr");

    let mut state2 = base_state(&base2, &head2, &["alice"]);
    state2.pr_author = "alice".into();
    state2
        .teams
        .insert("my-org/devs".into(), vec!["alice".into()]);
    state2.activity_responses = vec![Some(activity_by("alice", &head2))];
    let mock2 = MockGitHub::start(&repo2.path, state2);
    let gh_out2 = out_dir.path().join("out2");
    assert!(run_check(&repo2, &mock2.base_url, 42, &gh_out2)
        .status
        .success());
    assert!(mock2
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .any(|(_, url)| url.contains("/activity")));
}

#[test]
fn empty_owners_and_leading_slash_per_file_block_pr() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    repo.write("OWNERS", "# empty file\n");
    let head_sha = repo.commit("pr");

    let mock = MockGitHub::start(
        &repo.path,
        base_state(&base_sha, &head_sha, &["author", "alice"]),
    );
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(!run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(mock.state.lock().unwrap().comments[0]["body"]
        .as_str()
        .unwrap()
        .contains("has no rules"));

    let repo2 = TestRepo::new();
    repo2.write("OWNERS", "@root1\n@root2\n");
    repo2.write("sub/a.rs", "v1\n");
    let base2 = repo2.commit("base");
    repo2.checkout_new("feature");
    repo2.write("OWNERS", "per-file /sub/*.rs=@alice\n");
    let head2 = repo2.commit("pr");

    let mock2 = MockGitHub::start(
        &repo2.path,
        base_state(&base2, &head2, &["author", "alice"]),
    );
    let gh_out2 = out_dir.path().join("out2");
    assert!(!run_check(&repo2, &mock2.base_url, 42, &gh_out2)
        .status
        .success());
    assert!(mock2.state.lock().unwrap().comments[0]["body"]
        .as_str()
        .unwrap()
        .contains("must not start with '/'"));
}

#[test]
fn trusted_pusher_case_insensitive_and_head_owners_spoof_ignored() {
    let repo = TestRepo::new();
    repo.write("owners.toml", "trusted_pushers = [\"My-Bot[bot]\"]\n");
    repo.write("OWNERS", "@author\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("owners.toml", "self_approval = true\n");
    repo.write("OWNERS", "*\n");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author"]);
    state.activity_responses = vec![Some(activity_by("my-bot[bot]", &head_sha))];
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));

    let mut state2 = base_state(&base_sha, &head_sha, &["author", "outsider"]);
    state2.pr_author = "outsider".into();
    let mock2 = MockGitHub::start(&repo.path, state2);
    let gh_out2 = out_dir.path().join("out2");
    assert!(run_check(&repo, &mock2.base_url, 42, &gh_out2)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out2)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn older_commit_approval_unowned_deny_request_modes_and_comment_authorship() {
    let repo = TestRepo::new();
    repo.write(
        "owners.toml",
        "unowned = \"deny\"\nrequest_reviews = \"all\"\n",
    );
    repo.write("OWNERS", "@parent\n");
    repo.write("sub/OWNERS", "@alice\n");
    repo.write("sub/a.rs", "v1\n");
    repo.write("sub/b.rs", "v1\n");
    repo.write("unowned.txt", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("sub/a.rs", "v2\n");
    repo.write("sub/b.rs", "v2\n");
    let commit1 = repo.commit("c1");

    repo.write("sub/a.rs", "v3\n");
    repo.write("unowned.txt", "v2\n");
    let head_sha = repo.commit("c2");

    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "alice", "parent", "stranger"],
    );
    state.requested_reviewers = vec!["alice".into()];
    state.comments = vec![json!({
        "id": 999,
        "issue_number": 42,
        "body": "<!-- codeowned:marker -->\n### ✅ Approved by owners\n",
        "user": { "login": "stranger" },
        "performed_via_github_app": Value::Null,
    })];
    state.next_comment_id = 1000;
    state.reviews = vec![
        json!({ "user": { "login": "alice" }, "state": "APPROVED", "commit_id": commit1 }),
        json!({ "user": { "login": "stranger" }, "state": "APPROVED", "commit_id": head_sha }),
    ];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    let st = mock.state.lock().unwrap();
    assert_eq!(st.comments.len(), 2);
    assert!(st.comments[0]["body"]
        .as_str()
        .unwrap()
        .contains("Approved by owners"));
    assert!(st.comments[1]["body"]
        .as_str()
        .unwrap()
        .contains("sub/a.rs"));
    assert_eq!(st.posted_review_requests.len(), 1);
    assert_eq!(st.posted_review_requests[0]["reviewers"], json!(["parent"]));
}

#[test]
fn low_noparent_warning_and_app_patch_403_fallback() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("sub/OWNERS", "set noparent\n@alice\n@retired\n");
    repo.write("sub/f.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("sub/f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice", "root1", "root2"]);
    state.token_user = None;
    state.reject_comment_patch = true;
    state.comments = vec![json!({
        "id": 77,
        "issue_number": 42,
        "body": "<!-- codeowned:marker -->\nold",
        "user": { "login": "other-app[bot]" },
        "performed_via_github_app": { "id": 12 },
    })];
    state.next_comment_id = 100;

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    let st = mock.state.lock().unwrap();
    assert_eq!(st.comments.len(), 2);
    assert!(st.comments[1]["body"]
        .as_str()
        .unwrap()
        .contains("currently has only 1 owner(s)"));
}

#[test]
fn f9_remaining_mutation_guards() {
    let out_dir = TempDir::new().unwrap();

    // 1. M22 (unfetchable approval commit), M23 (activity 403), N02 (head mismatch),
    //    M29 (changes requested blocks author self-approval), N18 (self_approval=false), N04 (draft).
    let repo = TestRepo::new();
    repo.write("OWNERS", "@author\n@reviewer\n");
    repo.write("f.rs", "v1\n");
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    repo.write("f.rs", "v2\n");
    let head_sha = repo.commit("pr");

    // Activity 403 disables self-approval, and unfetchable approval commit does not count.
    let mut s_act403 = base_state(&base_sha, &head_sha, &["author", "reviewer"]);
    s_act403.activity_responses = vec![None];
    s_act403.reviews = vec![json!({
        "user": { "login": "reviewer" },
        "state": "APPROVED",
        "commit_id": "1111111111111111111111111111111111111111"
    })];
    let mock1 = MockGitHub::start(&repo.path, s_act403);
    let out1 = out_dir.path().join("o1");
    assert!(run_check(&repo, &mock1.base_url, 42, &out1)
        .status
        .success());
    assert!(fs::read_to_string(&out1)
        .unwrap()
        .contains("verdict=waiting"));

    // Activity with non-matching head SHA disables self-approval.
    let mut s_mismatch = base_state(&base_sha, &head_sha, &["author", "reviewer"]);
    s_mismatch.activity_responses = vec![Some(activity_by("author", &base_sha))];
    let mock2 = MockGitHub::start(&repo.path, s_mismatch);
    let out2 = out_dir.path().join("o2");
    assert!(run_check(&repo, &mock2.base_url, 42, &out2)
        .status
        .success());
    assert!(fs::read_to_string(&out2)
        .unwrap()
        .contains("verdict=waiting"));

    // Change request blocks author self-approval.
    let mut s_cr = base_state(&base_sha, &head_sha, &["author", "reviewer"]);
    s_cr.reviews = vec![json!({
        "user": { "login": "reviewer" },
        "state": "CHANGES_REQUESTED",
        "commit_id": head_sha
    })];
    let mock3 = MockGitHub::start(&repo.path, s_cr);
    let out3 = out_dir.path().join("o3");
    assert!(run_check(&repo, &mock3.base_url, 42, &out3)
        .status
        .success());
    assert!(fs::read_to_string(&out3)
        .unwrap()
        .contains("verdict=waiting"));

    // Draft PR posts status but no comment or review request.
    let mut s_draft = base_state(&base_sha, &head_sha, &["author", "reviewer"]);
    s_draft.pr_draft = true;
    s_draft.activity_responses = vec![None];
    let mock4 = MockGitHub::start(&repo.path, s_draft);
    let out4 = out_dir.path().join("o4");
    assert!(run_check(&repo, &mock4.base_url, 42, &out4)
        .status
        .success());
    assert!(mock4.state.lock().unwrap().comments.is_empty());
    assert!(mock4
        .state
        .lock()
        .unwrap()
        .posted_review_requests
        .is_empty());
    assert_eq!(mock4.state.lock().unwrap().posted_statuses.len(), 2);

    // 2. N18 (`self_approval = false` in config) blocks author self-approval.
    let repo_sa = TestRepo::new();
    repo_sa.write("owners.toml", "self_approval = false\n");
    repo_sa.write("OWNERS", "@author\n");
    repo_sa.write("f.rs", "v1\n");
    let base_sa = repo_sa.commit("base");
    repo_sa.checkout_new("feature");
    repo_sa.write("f.rs", "v2\n");
    let head_sa = repo_sa.commit("pr");
    let mock5 = MockGitHub::start(&repo_sa.path, base_state(&base_sa, &head_sa, &["author"]));
    let out5 = out_dir.path().join("o5");
    assert!(run_check(&repo_sa, &mock5.base_url, 42, &out5)
        .status
        .success());
    assert!(fs::read_to_string(&out5)
        .unwrap()
        .contains("verdict=waiting"));

    // 3. M13 (`set noparent` with 0 owners) and M11 (invalid UTF-8 OWNERS) fail check with error.
    let repo_np = TestRepo::new();
    repo_np.write("OWNERS", "@root1\n@root2\n");
    let base_np = repo_np.commit("base");
    repo_np.checkout_new("feature");
    repo_np.write("sub/OWNERS", "set noparent\n");
    let head_np = repo_np.commit("pr");
    let mock6 = MockGitHub::start(
        &repo_np.path,
        base_state(&base_np, &head_np, &["author", "root1", "root2"]),
    );
    let out6 = out_dir.path().join("o6");
    assert!(!run_check(&repo_np, &mock6.base_url, 42, &out6)
        .status
        .success());
    assert!(fs::read_to_string(&out6).unwrap().contains("verdict=error"));

    let repo_utf8 = TestRepo::new();
    repo_utf8.write("OWNERS", "@root\n");
    let base_u = repo_utf8.commit("base");
    repo_utf8.checkout_new("feature");
    fs::write(repo_utf8.path.join("OWNERS"), [0xff, 0xfe, 0xfd]).unwrap();
    let head_u = repo_utf8.commit("bad utf8");
    let mock7 = MockGitHub::start(
        &repo_utf8.path,
        base_state(&base_u, &head_u, &["author", "root"]),
    );
    let out7 = out_dir.path().join("o7");
    assert!(!run_check(&repo_utf8, &mock7.base_url, 42, &out7)
        .status
        .success());
    assert!(fs::read_to_string(&out7).unwrap().contains("verdict=error"));
}

/// Changes files in `a/b`, owned by @bob below @root, and returns the verdict and comment after
/// `approver` approves. Files on `main` can change after the branch was created.
fn verdict_after_approval(
    before: &[(&str, &str)],
    later_on_main: &[(&str, &str)],
    change: &[(&str, &str)],
    approver: &str,
) -> (String, String) {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root\n");
    repo.write("a/b/OWNERS", "@bob\n@carol\n");
    for (path, text) in before {
        repo.write(path, text);
    }
    let base_sha = repo.commit("base");
    repo.checkout_new("feature");
    for (path, text) in change {
        repo.write(path, text);
    }
    let head_sha = repo.commit("pr");
    let mut tip_sha = base_sha;
    if !later_on_main.is_empty() {
        git(&repo.path, &["checkout", "main"]);
        for (path, text) in later_on_main {
            repo.write(path, text);
        }
        tip_sha = repo.commit("later");
    }

    let mut state = base_state(&tip_sha, &head_sha, &["author", "root", "bob", "carol"]);
    state.reviews =
        vec![json!({ "user": { "login": approver }, "state": "APPROVED", "commit_id": head_sha })];
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    run_check(&repo, &mock.base_url, 42, &gh_out);
    let output = fs::read_to_string(&gh_out).unwrap();
    let verdict = output
        .lines()
        .find_map(|line| line.strip_prefix("verdict="))
        .unwrap()
        .to_string();
    let comment = mock.state.lock().unwrap().comments[0]["body"].to_string();
    (verdict, comment)
}

#[test]
fn only_parent_owners_can_approve_adding_noparent() {
    let before = [("x/OWNERS", "set noparent\n@bob\n@carol\n")];
    for added in [
        "set noparent\n",
        "per-file *.sql=set noparent\n",
        "include /x/OWNERS\n",
    ] {
        let text = format!("@bob\n@carol\nper-file *.sql=@bob,@carol\n{added}");
        let change = [("a/b/OWNERS", text.as_str())];
        let (verdict, comment) = verdict_after_approval(&before, &[], &change, "bob");
        assert_eq!(verdict, "waiting");
        assert!(
            comment.contains("`a/b/OWNERS` adds `set noparent`"),
            "{comment}"
        );
        let (verdict, comment) = verdict_after_approval(&before, &[], &change, "root");
        assert_eq!(verdict, "approved");
        assert!(!comment.contains("adds `set noparent`"), "{comment}");
    }
}

#[test]
fn own_owners_can_edit_a_file_that_already_has_noparent() {
    let before = [("a/b/OWNERS", "set noparent\n@bob\n@carol\n")];
    let change = [(
        "a/b/OWNERS",
        "set noparent\n@bob\n@carol\n@dave\nper-file *.md=*\n",
    )];
    assert_eq!(
        verdict_after_approval(&before, &[], &change, "bob").0,
        "approved"
    );
}

#[test]
fn noparent_cannot_be_added_through_an_included_file() {
    let before = [
        ("a/b/OWNERS", "@bob\n@carol\ninclude sub/OWNERS\n"),
        ("a/b/sub/OWNERS", "@bob\n@carol\n"),
    ];
    let change = [("a/b/sub/OWNERS", "set noparent\n@bob\n@carol\n")];
    let (verdict, comment) = verdict_after_approval(&before, &[], &change, "bob");
    assert_eq!(verdict, "error");
    assert!(comment.contains("a file it includes adds"), "{comment}");
}

#[test]
fn noparent_that_is_already_on_the_base_branch_is_not_added_again() {
    let noparent = "set noparent\n@bob\n@carol\n";
    let main = [("a/b/OWNERS", noparent)];
    let change = [("a/b/OWNERS", noparent), ("a/b/c/OWNERS", "@carol\n")];
    assert_eq!(
        verdict_after_approval(&[], &main, &change, "bob").0,
        "approved"
    );
}

#[test]
fn noparent_that_the_base_branch_removed_later_is_not_added_by_the_pr() {
    let before = [("a/b/OWNERS", "set noparent\n@bob\n@carol\n")];
    let main = [("a/b/OWNERS", "@bob\n@carol\n")];
    let change = [("a/b/OWNERS", "set noparent\n@bob\n@carol\n@dave\n")];
    assert_eq!(
        verdict_after_approval(&before, &main, &change, "bob").0,
        "approved"
    );
}
