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
    base_tip_sha: String,
    pr_number: u64,
    pr_author: String,
    pr_base_ref: String,
    pr_base_sha: String,
    pr_head_ref: String,
    pr_head_sha: String,
    extra_prs: Vec<Value>,
    pr_head_sha_on_reread: Option<String>,
    pr_base_sha_on_reread: Option<String>,
    pr_draft: bool,
    requested_reviewers: Vec<String>,
    requested_teams: Vec<String>,
    reviews: Vec<Value>,
    /// Queue of activity responses; pops from front on each call until 1 remains.
    activity_responses: Vec<Option<Vec<Value>>>,
    write_collaborators: Vec<String>,
    teams: HashMap<String, Vec<String>>,
    comments: Vec<Value>,
    token_user: Option<String>,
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

    let (status, resp_json) = route_request(method, path, &body_str, state, repo_dir);
    let resp_body = resp_json.to_string();
    let reply = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(reply.as_bytes());
}

fn route_request(
    method: &str,
    path: &str,
    body: &str,
    state: &Arc<Mutex<MockState>>,
    repo_dir: &Path,
) -> (u16, Value) {
    let mut st = state.lock().unwrap();

    if method == "GET" && path == "/user" {
        return match &st.token_user {
            Some(login) => (200, json!({ "login": login })),
            None => (
                403,
                json!({ "message": "Resource not accessible by integration" }),
            ),
        };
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
        return (200, pr_json(&st, st.pr_number, &head_sha, &base_sha));
    }

    if method == "GET"
        && path.starts_with("/repos/my-org/repo/pulls/")
        && path.ends_with("/reviews")
    {
        return (200, Value::Array(st.reviews.clone()));
    }

    if method == "GET" && path == "/repos/my-org/repo/pulls" {
        let mut list = vec![pr_json(&st, st.pr_number, &st.pr_head_sha, &st.pr_base_sha)];
        list.extend(st.extra_prs.clone());
        return (200, Value::Array(list));
    }

    if method == "GET" && path.starts_with("/repos/my-org/repo/branches/") {
        return (
            200,
            json!({
                "protected": st.branch_protected,
                "commit": { "sha": st.base_tip_sha }
            }),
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
                return (404, json!({ "message": "Not Found" }));
            }
            let mb = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return (200, json!({ "merge_base_commit": { "sha": mb } }));
        }
    }

    if method == "GET" && path == "/repos/my-org/repo/collaborators" {
        let arr: Vec<Value> = st
            .write_collaborators
            .iter()
            .map(|u| json!({ "login": u }))
            .collect();
        return (200, Value::Array(arr));
    }

    if method == "GET" && path.ends_with("/activity") {
        let next = if st.activity_responses.len() > 1 {
            st.activity_responses.remove(0)
        } else {
            st.activity_responses.first().cloned().unwrap_or(None)
        };
        return match next {
            Some(events) => (200, Value::Array(events)),
            None => (403, json!({ "message": "Forbidden" })),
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
                (200, Value::Array(arr))
            }
            None => (403, json!({ "message": "team unreadable" })),
        };
    }

    if method == "POST" && path.starts_with("/repos/my-org/repo/statuses/") {
        let payload: Value = serde_json::from_str(body).unwrap();
        st.posted_statuses.push(payload);
        return (201, json!({ "id": 1 }));
    }

    if method == "GET"
        && path.starts_with("/repos/my-org/repo/issues/")
        && path.ends_with("/comments")
    {
        return (200, Value::Array(st.comments.clone()));
    }

    if method == "POST"
        && path.starts_with("/repos/my-org/repo/issues/")
        && path.ends_with("/comments")
    {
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
            "body": payload["body"],
            "user": { "login": user_login },
            "performed_via_github_app": app_field,
        });
        st.comments.push(comment.clone());
        return (201, comment);
    }

    if method == "PATCH" && path.starts_with("/repos/my-org/repo/issues/comments/") {
        let id: u64 = path
            .trim_start_matches("/repos/my-org/repo/issues/comments/")
            .parse()
            .unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        for c in &mut st.comments {
            if c["id"].as_u64() == Some(id) {
                c["body"] = payload["body"].clone();
                return (200, c.clone());
            }
        }
        return (404, json!({ "message": "Not Found" }));
    }

    if method == "POST"
        && path.starts_with("/repos/my-org/repo/pulls/")
        && path.ends_with("/requested_reviewers")
    {
        let payload: Value = serde_json::from_str(body).unwrap();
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
        return (201, json!({}));
    }

    (
        404,
        json!({ "message": format!("unhandled {method} {path}") }),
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
            "repo": { "full_name": "my-org/repo" }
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
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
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
fn restricted_glob_matches_zero_dirs() {
    let repo = TestRepo::new();
    repo.write("owners/DB_OWNERS", "@dba1\n@dba2\n");
    repo.write(
        "owners.toml",
        "[[restricted]]\nfiles = [\"src/product/**/*.sql\"]\nowners = \"/owners/DB_OWNERS\"\n",
    );
    repo.write("src/product/OWNERS", "@prod\n");
    repo.write("src/product/direct.sql", "SELECT 1;\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("src/product/direct.sql", "SELECT 2;\n");
    let head_sha = repo.commit("edit direct sql");

    let mut state = base_state(&base_sha, &head_sha, &["author", "dba1", "dba2", "prod"]);
    state.reviews =
        vec![json!({ "user": { "login": "prod" }, "state": "APPROVED", "commit_id": head_sha })];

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
fn restricted_cannot_be_bypassed_by_per_file() {
    let repo = TestRepo::new();
    repo.write("owners/DB_OWNERS", "@dba1\n@dba2\n");
    repo.write(
        "owners.toml",
        "[[restricted]]\nfiles = [\"src/product/**/*.sql\"]\nowners = \"/owners/DB_OWNERS\"\n",
    );
    repo.write("src/product/OWNERS", "@prod\nper-file *=@bypass\n");
    repo.write("src/product/sub/query.sql", "SELECT 1;\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("src/product/sub/query.sql", "SELECT 2;\n");
    let head_sha = repo.commit("edit sql");

    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "dba1", "dba2", "prod", "bypass"],
    );
    state.reviews =
        vec![json!({ "user": { "login": "bypass" }, "state": "APPROVED", "commit_id": head_sha })];

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    mock.state
        .lock()
        .unwrap()
        .reviews
        .push(json!({ "user": { "login": "dba1" }, "state": "APPROVED", "commit_id": head_sha }));
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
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
fn restricted_recovers_stuck_noparent() {
    let repo = TestRepo::new();
    repo.write("owners/ROOT_OWNERS", "@root1\n@root2\n");
    repo.write("a/b/OWNERS", "set noparent\n@departed\n");
    repo.write(
        "owners.toml",
        "[[restricted]]\nfiles = [\"a/b/OWNERS\"]\nowners = \"/owners/ROOT_OWNERS\"\n",
    );
    let base_sha = repo.commit("base");

    repo.checkout_new("pr_recover");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n@ab2\n");
    let head_sha = repo.commit("recover");
    let mut state = base_state(
        &base_sha,
        &head_sha,
        &["author", "root1", "root2", "ab1", "ab2"],
    );
    state.reviews =
        vec![json!({ "user": { "login": "root1" }, "state": "APPROVED", "commit_id": head_sha })];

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

#[test]
fn unprotected_base_branch_skipped() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut state = base_state(&base_sha, &head_sha, &["author", "alice"]);
    state.branch_protected = false;
    state.pr_base_ref = "attacker".into();
    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&repo, &mock.base_url, 42, &gh_out)
        .status
        .success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=skipped"));
    assert!(mock.state.lock().unwrap().posted_statuses.is_empty());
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
