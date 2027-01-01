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
    pr_head_sha_on_reread: Option<String>,
    pr_draft: bool,
    requested_reviewers: Vec<String>,
    reviews: Vec<Value>,
    pr_commits: Vec<String>,
    activity: Option<Vec<Value>>, // None => 403 Forbidden
    permissions: HashMap<String, String>,
    teams: HashMap<String, Vec<String>>,
    comments: Vec<Value>,
    token_user: Option<String>, // None => /user returns 403 (App token)
    posted_statuses: Vec<Value>,
    posted_review_requests: Vec<Value>,
    next_comment_id: u64,
}

struct MockGitHub {
    base_url: String,
    state: Arc<Mutex<MockState>>,
    _stop: Arc<Mutex<bool>>,
}

impl MockGitHub {
    fn start(repo_dir: &Path, initial: MockState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let clone_url = format!("file://{}", repo_dir.display());
        let state = Arc::new(Mutex::new(initial));
        let stop = Arc::new(Mutex::new(false));

        let st = Arc::clone(&state);
        let st_clone = clone_url.clone();
        let repo_path = repo_dir.to_path_buf();

        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let st = Arc::clone(&st);
                let clone_url = st_clone.clone();
                let repo_path = repo_path.clone();
                thread::spawn(move || {
                    handle_connection(&mut stream, &st, &clone_url, &repo_path);
                });
            }
        });

        Self {
            base_url,
            state,
            _stop: stop,
        }
    }
}

fn handle_connection(
    stream: &mut std::net::TcpStream,
    state: &Arc<Mutex<MockState>>,
    clone_url: &str,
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

    let (status, resp_json) = route_request(method, path, &body_str, state, clone_url, repo_dir);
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
    clone_url: &str,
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
        let requested: Vec<Value> = st
            .requested_reviewers
            .iter()
            .map(|u| json!({ "login": u }))
            .collect();
        return (
            200,
            json!({
                "number": st.pr_number,
                "draft": st.pr_draft,
                "user": { "login": st.pr_author },
                "head": {
                    "ref": st.pr_head_ref,
                    "sha": head_sha,
                    "repo": { "full_name": "my-org/repo", "clone_url": clone_url }
                },
                "base": {
                    "ref": st.pr_base_ref,
                    "sha": st.pr_base_sha,
                    "repo": { "full_name": "my-org/repo", "clone_url": clone_url }
                },
                "requested_reviewers": requested
            }),
        );
    }

    if method == "GET" && path == "/repos/my-org/repo/pulls" {
        let requested: Vec<Value> = st
            .requested_reviewers
            .iter()
            .map(|u| json!({ "login": u }))
            .collect();
        return (
            200,
            json!([{
                "number": st.pr_number,
                "draft": st.pr_draft,
                "user": { "login": st.pr_author },
                "head": {
                    "ref": st.pr_head_ref,
                    "sha": st.pr_head_sha,
                    "repo": { "full_name": "my-org/fork", "clone_url": clone_url }
                },
                "base": {
                    "ref": st.pr_base_ref,
                    "sha": st.pr_base_sha,
                    "repo": { "full_name": "my-org/repo", "clone_url": clone_url }
                },
                "requested_reviewers": requested
            }]),
        );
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

    if method == "GET" && path == format!("/repos/my-org/repo/pulls/{}/reviews", st.pr_number) {
        return (200, Value::Array(st.reviews.clone()));
    }

    if method == "GET" && path == format!("/repos/my-org/repo/pulls/{}/commits", st.pr_number) {
        let commits: Vec<Value> = st.pr_commits.iter().map(|s| json!({ "sha": s })).collect();
        return (200, Value::Array(commits));
    }

    if method == "GET" && path.ends_with("/activity") {
        return match &st.activity {
            Some(events) => (200, Value::Array(events.clone())),
            None => (403, json!({ "message": "Forbidden" })),
        };
    }

    if method == "GET" && path.starts_with("/repos/my-org/repo/collaborators/") {
        let rest = path.trim_start_matches("/repos/my-org/repo/collaborators/");
        let user = rest.trim_end_matches("/permission").to_ascii_lowercase();
        return match st.permissions.get(&user) {
            Some(perm) => (200, json!({ "permission": perm })),
            None => (404, json!({ "message": "Not Found" })),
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

    if method == "GET" && path == format!("/repos/my-org/repo/issues/{}/comments", st.pr_number) {
        return (200, Value::Array(st.comments.clone()));
    }

    if method == "POST" && path == format!("/repos/my-org/repo/issues/{}/comments", st.pr_number) {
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
        && path
            == format!(
                "/repos/my-org/repo/pulls/{}/requested_reviewers",
                st.pr_number
            )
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
        return (201, json!({}));
    }

    (
        404,
        json!({ "message": format!("unhandled {method} {path}") }),
    )
}

struct TestRepo {
    _dir: TempDir,
    path: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_path_buf();
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "dev@example.com"]);
        git(&path, &["config", "user.name", "Dev"]);
        git(&path, &["config", "uploadpack.allowFilter", "true"]);
        git(&path, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        Self { _dir: dir, path }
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

    fn checkout(&self, branch: &str) {
        git(&self.path, &["checkout", branch]);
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

fn run_check(api_url: &str, pr: u64, output_file: &Path) -> std::process::Output {
    let mut cmd = CargoCmd::cargo_bin("codeowned").unwrap();
    cmd.args([
        "check",
        "--repo",
        "my-org/repo",
        "--pr",
        &pr.to_string(),
        "--token",
        "test-token",
    ])
    .env("GITHUB_API_URL", api_url)
    .env("GITHUB_OUTPUT", output_file);
    cmd.output().unwrap()
}

#[test]
fn e2e_blocked_then_approved_updates_comment_without_re_requesting() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root\n");
    repo.write("src/billing/OWNERS", "@alice\n");
    repo.write("src/billing/a.rs", "fn a() {}\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("src/billing/a.rs", "fn a() { let _ = 1; }\n");
    let head_sha = repo.commit("pr commit");

    let mut perms = HashMap::new();
    perms.insert("author".into(), "write".into());
    perms.insert("alice".into(), "write".into());
    perms.insert("root".into(), "admin".into());

    let state = MockState {
        branch_protected: true,
        base_tip_sha: base_sha.clone(),
        pr_number: 42,
        pr_author: "author".into(),
        pr_base_ref: "main".into(),
        pr_base_sha: base_sha.clone(),
        pr_head_ref: "feature".into(),
        pr_head_sha: head_sha.clone(),
        pr_commits: vec![head_sha.clone()],
        activity: Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": head_sha,
            "activity_type": "push"
        })]),
        permissions: perms,
        token_user: Some("codeowned-bot".into()),
        ..Default::default()
    };

    let mock = MockGitHub::start(&repo.path, state);
    let out_file = TempDir::new().unwrap();
    let gh_out = out_file.path().join("output");

    // 1. Blocked initially.
    let res1 = run_check(&mock.base_url, 42, &gh_out);
    assert!(
        res1.status.success(),
        "{}",
        String::from_utf8_lossy(&res1.stderr)
    );
    let output_text = fs::read_to_string(&gh_out).unwrap();
    assert!(output_text.contains("verdict=waiting"));

    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.posted_statuses.len(), 2);
        assert_eq!(st.posted_statuses[0]["state"], "pending");
        assert_eq!(st.posted_statuses[1]["state"], "pending");
        assert_eq!(
            st.posted_statuses[1]["description"],
            "Waiting for code owner approvals"
        );
        assert_eq!(st.comments.len(), 1);
        assert!(st.comments[0]["body"].as_str().unwrap().contains("@alice"));
        assert_eq!(st.posted_review_requests.len(), 1);
        assert_eq!(st.posted_review_requests[0]["reviewers"], json!(["alice"]));
    }

    // 2. Alice approves -> check passes, edits the SAME comment, posts success status.
    {
        let mut st = mock.state.lock().unwrap();
        st.reviews.push(json!({
            "user": { "login": "alice" },
            "state": "APPROVED",
            "commit_id": head_sha
        }));
    }
    fs::write(&gh_out, "").unwrap();
    let res2 = run_check(&mock.base_url, 42, &gh_out);
    assert!(res2.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.comments.len(), 1, "comment must be edited in place");
        assert!(st.comments[0]["body"]
            .as_str()
            .unwrap()
            .contains("Approved by owners"));
        let last_status = st.posted_statuses.last().unwrap();
        assert_eq!(last_status["state"], "success");
        assert_eq!(
            last_status["description"],
            "Every code owner group approved"
        );
    }
}

#[test]
fn e2e_forged_commit_author_and_other_pusher_disables_self_approval() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    // Forged commit author claims to be alice, while GitHub activity says mallory pushed!
    git(&repo.path, &["config", "user.email", "alice@example.com"]);
    git(&repo.path, &["config", "user.name", "alice"]);
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("forged");

    let mut perms = HashMap::new();
    perms.insert("alice".into(), "write".into());
    perms.insert("mallory".into(), "write".into());

    let state = MockState {
        branch_protected: true,
        base_tip_sha: base_sha.clone(),
        pr_number: 1,
        pr_author: "alice".into(),
        pr_base_ref: "main".into(),
        pr_base_sha: base_sha.clone(),
        pr_head_ref: "feature".into(),
        pr_head_sha: head_sha.clone(),
        pr_commits: vec![head_sha.clone()],
        activity: Some(vec![json!({
            "actor": { "login": "mallory" },
            "before": base_sha,
            "after": head_sha,
            "activity_type": "push"
        })]),
        permissions: perms,
        ..Default::default()
    };

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let res = run_check(&mock.base_url, 1, &gh_out);
    assert!(res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
    let st = mock.state.lock().unwrap();
    assert!(st.comments[0]["body"].as_str().unwrap().contains("mallory"));
}

#[test]
fn e2e_files_added_after_approval_renames_and_dismissed_or_change_request_and_lost_access() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root\n");
    repo.write("a/OWNERS", "@alice\n");
    repo.write("b/OWNERS", "@bob\n");
    repo.write("a/old.rs", "old\n");
    repo.write("b/keep.rs", "keep\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("a/old.rs", "changed\n");
    let c1_sha = repo.commit("c1");

    // Rename a/old.rs -> b/moved.rs (needs BOTH a/OWNERS and b/OWNERS!).
    git(&repo.path, &["mv", "a/old.rs", "b/moved.rs"]);
    let c2_sha = repo.commit("c2");

    let mut perms = HashMap::new();
    perms.insert("author".into(), "write".into());
    perms.insert("alice".into(), "write".into());
    perms.insert("bob".into(), "write".into());
    perms.insert("root".into(), "admin".into());

    // 1. Alice approved c1 (before b/moved.rs existed). Wait: b/moved.rs wasn't in c1, so bob
    // still needs to approve b/moved.rs AND alice's c1 covers a/old.rs!
    let state = MockState {
        branch_protected: true,
        base_tip_sha: base_sha.clone(),
        pr_number: 2,
        pr_author: "author".into(),
        pr_base_ref: "main".into(),
        pr_base_sha: base_sha.clone(),
        pr_head_ref: "feature".into(),
        pr_head_sha: c2_sha.clone(),
        pr_commits: vec![c1_sha.clone(), c2_sha.clone()],
        activity: Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": c2_sha,
            "activity_type": "push"
        })]),
        reviews: vec![json!({
            "user": { "login": "alice" },
            "state": "APPROVED",
            "commit_id": c1_sha
        })],
        permissions: perms,
        ..Default::default()
    };

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    let res = run_check(&mock.base_url, 2, &gh_out);
    assert!(res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    // 2. Bob approves c2 -> passes!
    {
        let mut st = mock.state.lock().unwrap();
        st.reviews.push(json!({
            "user": { "login": "bob" },
            "state": "APPROVED",
            "commit_id": c2_sha
        }));
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 2, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));

    // 3. Bob later requests changes -> blocked!
    {
        let mut st = mock.state.lock().unwrap();
        st.reviews.push(json!({
            "user": { "login": "bob" },
            "state": "CHANGES_REQUESTED",
            "commit_id": c2_sha
        }));
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 2, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    // 4. Bob approves again, then his review is DISMISSED -> blocked!
    {
        let mut st = mock.state.lock().unwrap();
        st.reviews.push(json!({
            "user": { "login": "bob" },
            "state": "APPROVED",
            "commit_id": c2_sha
        }));
        st.reviews.push(json!({
            "user": { "login": "bob" },
            "state": "DISMISSED",
            "commit_id": c2_sha
        }));
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 2, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    // 5. Bob approves again, then loses write access -> blocked!
    {
        let mut st = mock.state.lock().unwrap();
        st.reviews.push(json!({
            "user": { "login": "bob" },
            "state": "APPROVED",
            "commit_id": c2_sha
        }));
        st.permissions.remove("bob");
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 2, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));
}

#[test]
fn e2e_symlink_owners_and_restricted_bypass_and_owners_noparent_and_recovery() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("owners/DB_OWNERS", "@dba1\n@dba2\n");
    repo.write(
        "owners.toml",
        "[[restricted]]\nfiles = [\"**/*.sql\"]\nowners = \"/owners/DB_OWNERS\"\n",
    );
    repo.write("a/OWNERS", "@a_owner\n");
    repo.write("a/b/OWNERS", "@ab1\n@ab2\nper-file *=@bypass\n");
    repo.write("a/b/query.sql", "SELECT 1;\n");
    let base_sha = repo.commit("base");

    // Test 1: per-file *=@bypass cannot bypass [[restricted]] on query.sql.
    repo.checkout_new("pr_sql");
    repo.write("a/b/query.sql", "SELECT 2;\n");
    let sql_head = repo.commit("edit sql");

    let mut perms = HashMap::new();
    for u in [
        "author", "root1", "root2", "dba1", "dba2", "a_owner", "ab1", "ab2", "bypass",
    ] {
        perms.insert(u.into(), "write".into());
    }

    let state = MockState {
        branch_protected: true,
        base_tip_sha: base_sha.clone(),
        pr_number: 3,
        pr_author: "author".into(),
        pr_base_ref: "main".into(),
        pr_base_sha: base_sha.clone(),
        pr_head_ref: "pr_sql".into(),
        pr_head_sha: sql_head.clone(),
        pr_commits: vec![sql_head.clone()],
        activity: Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": sql_head,
            "activity_type": "push"
        })]),
        reviews: vec![json!({
            "user": { "login": "bypass" },
            "state": "APPROVED",
            "commit_id": sql_head
        })],
        permissions: perms.clone(),
        ..Default::default()
    };

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    // @bypass approval must NOT pass query.sql.
    assert!(run_check(&mock.base_url, 3, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    // Test 2: a/b/OWNERS without set noparent can be approved by @a_owner (a/OWNERS).
    repo.checkout("main");
    repo.checkout_new("pr_ab_owners");
    repo.write("a/b/OWNERS", "@ab1\n@ab2\n");
    let ab_head = repo.commit("edit a/b/OWNERS");
    {
        let mut st = mock.state.lock().unwrap();
        st.pr_head_ref = "pr_ab_owners".into();
        st.pr_head_sha = ab_head.clone();
        st.pr_commits = vec![ab_head.clone()];
        st.activity = Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": ab_head,
            "activity_type": "push"
        })]);
        st.reviews = vec![json!({
            "user": { "login": "a_owner" },
            "state": "APPROVED",
            "commit_id": ab_head
        })];
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 3, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));

    // Test 3: symlinked OWNERS fails the check!
    repo.checkout("main");
    repo.checkout_new("pr_symlink");
    std::os::unix::fs::symlink("../OWNERS", repo.path.join("a/b/OWNERS_LINK")).unwrap();
    // Replace a/b/OWNERS with a symlink on a new branch and commit as base_tip to test base symlink.
    fs::remove_file(repo.path.join("a/b/OWNERS")).unwrap();
    std::os::unix::fs::symlink("../OWNERS", repo.path.join("a/b/OWNERS")).unwrap();
    let sym_sha = repo.commit("symlink owners");
    {
        let mut st = mock.state.lock().unwrap();
        st.base_tip_sha = sym_sha.clone();
        st.pr_base_sha = sym_sha;
        st.pr_head_sha = ab_head.clone();
    }
    fs::write(&gh_out, "").unwrap();
    let err_res = run_check(&mock.base_url, 3, &gh_out);
    assert!(
        !err_res.status.success(),
        "symlinked OWNERS must fail the check"
    );
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));
}

#[test]
fn e2e_second_pr_unprotected_branch_is_skipped_and_toctou_and_workflow_run() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@alice\n@bob\n");
    repo.write("file.rs", "v1\n");
    let base_sha = repo.commit("base");

    repo.checkout_new("feature");
    repo.write("file.rs", "v2\n");
    let head_sha = repo.commit("pr");

    let mut perms = HashMap::new();
    perms.insert("author".into(), "write".into());
    perms.insert("alice".into(), "write".into());
    perms.insert("bob".into(), "write".into());

    // 1. Unprotected branch (second-PR trick): skipped, NO status posted!
    let state = MockState {
        branch_protected: false,
        base_tip_sha: base_sha.clone(),
        pr_number: 7,
        pr_author: "author".into(),
        pr_base_ref: "attacker-branch".into(),
        pr_base_sha: base_sha.clone(),
        pr_head_ref: "feature".into(),
        pr_head_sha: head_sha.clone(),
        pr_commits: vec![head_sha.clone()],
        permissions: perms,
        ..Default::default()
    };

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");
    let res = run_check(&mock.base_url, 7, &gh_out);
    assert!(res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=skipped"));
    assert!(mock.state.lock().unwrap().posted_statuses.is_empty());

    // 2. Protected branch + workflow_run event with empty pull_requests list -> looks up PR.
    {
        let mut st = mock.state.lock().unwrap();
        st.branch_protected = true;
        st.pr_base_ref = "main".into();
        st.activity = Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": head_sha,
            "activity_type": "push"
        })]);
    }
    let event_file = out_dir.path().join("event.json");
    fs::write(
        &event_file,
        json!({
            "repository": { "full_name": "my-org/repo" },
            "workflow_run": {
                "head_branch": "feature",
                "head_sha": head_sha,
                "head_repository": { "full_name": "my-org/fork" },
                "pull_requests": []
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&gh_out, "").unwrap();
    let mut cmd = CargoCmd::cargo_bin("codeowned").unwrap();
    cmd.args(["check", "--token", "test-token"])
        .env("GITHUB_API_URL", &mock.base_url)
        .env("GITHUB_EVENT_NAME", "workflow_run")
        .env("GITHUB_EVENT_PATH", &event_file)
        .env("GITHUB_OUTPUT", &gh_out);
    let wr_res = cmd.output().unwrap();
    assert!(
        wr_res.status.success(),
        "{}",
        String::from_utf8_lossy(&wr_res.stderr)
    );
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    // 3. TOCTOU: PR head changes during evaluation -> fails instead of reporting success.
    {
        let mut st = mock.state.lock().unwrap();
        st.pr_head_sha_on_reread = Some("0123456789abcdef0123456789abcdef01234567".into());
    }
    fs::write(&gh_out, "").unwrap();
    let toctou_res = run_check(&mock.base_url, 7, &gh_out);
    assert!(!toctou_res.status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));
}

#[test]
fn e2e_ab_owners_noparent_and_recovery_and_app_token_comment_and_min_two_owners() {
    let repo = TestRepo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("owners/ROOT_OWNERS", "@root1\n@root2\n");
    repo.write("a/OWNERS", "@a_owner\n");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n@ab2\n");
    let base_sha = repo.commit("base");

    let mut perms = HashMap::new();
    for u in ["author", "root1", "root2", "a_owner", "ab1", "ab2"] {
        perms.insert(u.into(), "write".into());
    }

    // 1. PR edits a/b/OWNERS (which has set noparent). @a_owner cannot approve it, @ab1 can.
    repo.checkout_new("pr_ab");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n@ab2\n# ok\n");
    let ab_sha = repo.commit("edit ab");

    let state = MockState {
        branch_protected: true,
        base_tip_sha: base_sha.clone(),
        pr_number: 11,
        pr_author: "author".into(),
        pr_base_ref: "main".into(),
        pr_base_sha: base_sha.clone(),
        pr_head_ref: "pr_ab".into(),
        pr_head_sha: ab_sha.clone(),
        pr_commits: vec![ab_sha.clone()],
        activity: Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": ab_sha,
            "activity_type": "push"
        })]),
        reviews: vec![json!({
            "user": { "login": "a_owner" },
            "state": "APPROVED",
            "commit_id": ab_sha
        })],
        permissions: perms.clone(),
        token_user: None, // Simulate GitHub App installation token (/user => 403)
        ..Default::default()
    };

    let mock = MockGitHub::start(&repo.path, state);
    let out_dir = TempDir::new().unwrap();
    let gh_out = out_dir.path().join("out");

    assert!(run_check(&mock.base_url, 11, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=waiting"));

    // Now @ab1 approves -> passes AND updates the App's comment in place!
    {
        let mut st = mock.state.lock().unwrap();
        st.reviews.push(json!({
            "user": { "login": "ab1" },
            "state": "APPROVED",
            "commit_id": ab_sha
        }));
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 11, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
    assert_eq!(mock.state.lock().unwrap().comments.len(), 1);

    // 2. PR leaving set noparent with < 2 write-access owners fails!
    repo.checkout("main");
    repo.checkout_new("pr_one_owner");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n");
    let one_sha = repo.commit("one owner");
    {
        let mut st = mock.state.lock().unwrap();
        st.pr_head_ref = "pr_one_owner".into();
        st.pr_head_sha = one_sha.clone();
        st.pr_commits = vec![one_sha.clone()];
        st.activity = Some(vec![json!({
            "actor": { "login": "author" },
            "before": base_sha,
            "after": one_sha,
            "activity_type": "push"
        })]);
    }
    fs::write(&gh_out, "").unwrap();
    assert!(!run_check(&mock.base_url, 11, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=error"));

    // 3. Recovery: a/b/OWNERS has set noparent with 0 active owners on base, and owners.toml
    // has [[restricted]] pointing a/b/OWNERS to ROOT_OWNERS -> @root1 can approve fixing it!
    repo.checkout("main");
    repo.checkout_new("recovery_base");
    repo.write("a/b/OWNERS", "set noparent\n@departed\n");
    repo.write(
        "owners.toml",
        "[[restricted]]\nfiles = [\"a/b/OWNERS\"]\nowners = \"/owners/ROOT_OWNERS\"\n",
    );
    let rec_base = repo.commit("recovery base");
    repo.checkout_new("recovery_pr");
    repo.write("a/b/OWNERS", "set noparent\n@ab1\n@ab2\n");
    let rec_head = repo.commit("fix stuck owners");
    {
        let mut st = mock.state.lock().unwrap();
        st.base_tip_sha = rec_base.clone();
        st.pr_base_sha = rec_base.clone();
        st.pr_head_ref = "recovery_pr".into();
        st.pr_head_sha = rec_head.clone();
        st.pr_commits = vec![rec_head.clone()];
        st.activity = Some(vec![json!({
            "actor": { "login": "author" },
            "before": rec_base,
            "after": rec_head,
            "activity_type": "push"
        })]);
        st.reviews = vec![json!({
            "user": { "login": "root1" },
            "state": "APPROVED",
            "commit_id": rec_head
        })];
    }
    fs::write(&gh_out, "").unwrap();
    assert!(run_check(&mock.base_url, 11, &gh_out).status.success());
    assert!(fs::read_to_string(&gh_out)
        .unwrap()
        .contains("verdict=approved"));
}
