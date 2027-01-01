use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::Command as CargoCmd;
use tempfile::TempDir;

struct Repo {
    _dir: TempDir,
    path: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_path_buf();
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "dev@example.com"]);
        git(&path, &["config", "user.name", "Dev"]);
        Self { _dir: dir, path }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn track_all(&self) {
        git(&self.path, &["add", "-A"]);
        git(&self.path, &["commit", "-m", "commit"]);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn who_works_from_subdirectory_and_supports_json() {
    let repo = Repo::new();
    repo.write("OWNERS", "@root\n");
    repo.write("src/billing/OWNERS", "@alice\n");
    repo.write("src/billing/api.rs", "fn api() {}\n");
    repo.track_all();

    let sub = repo.path.join("src/billing");
    let out = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&sub)
        .args(["who", "api.rs"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("src/billing/api.rs"));
    assert!(stdout.contains("@alice [direct] (src/billing/OWNERS:1)"));
    assert!(stdout.contains("@root [parent] (OWNERS:1)"));

    let json_out = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&sub)
        .args(["who", "api.rs", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(v["path"], "src/billing/api.rs");
    assert_eq!(v["owners"][0]["owner"], "@alice");
}

#[test]
fn lint_catches_errors_and_warns_on_cycles_and_slash_globs() {
    let repo = Repo::new();
    repo.write("OWNERS", "include /sub/OWNERS\nper-file sub/*.rs=@alice\n");
    repo.write("sub/OWNERS", "include /OWNERS\n@bob\n");
    repo.write("sub/main.rs", "fn main() {}\n");
    repo.track_all();

    let ok = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(repo.path.join("sub"))
        .args(["lint"])
        .output()
        .unwrap();
    assert!(ok.status.success());
    let stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(stderr.contains("import cycle"));
    assert!(stderr.contains("contains '/'"));

    // Adding a bad line fails lint.
    repo.write("sub/OWNERS", "bad line here\n");
    let bad = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&repo.path)
        .args(["lint"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("sub/OWNERS:1"));
}

#[test]
fn init_fresh_and_migrations_with_comparison() {
    // 1. Fresh init creates starter files.
    let fresh = Repo::new();
    fresh.write("README.md", "hi\n");
    fresh.track_all();
    let res = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&fresh.path)
        .args(["init"])
        .output()
        .unwrap();
    assert!(res.status.success());
    assert!(fresh.path.join("owners.toml").exists());
    assert!(fresh.path.join("OWNERS").exists());
    assert!(fresh.path.join(".github/workflows/owners.yml").exists());
    assert!(fresh
        .path
        .join(".github/workflows/owners-review.yml")
        .exists());

    // 2. Migrate from GitHub CODEOWNERS.
    let gh_repo = Repo::new();
    gh_repo.write(".github/CODEOWNERS", "* @root\n/src/billing/ @alice\n");
    gh_repo.write("README.md", "hi\n");
    gh_repo.write("src/billing/a.rs", "fn a() {}\n");
    gh_repo.track_all();

    let res = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&gh_repo.path)
        .args(["init", "--from", "codeowners"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let out = String::from_utf8_lossy(&res.stdout);
    // .github/CODEOWNERS + README.md => same approvers (@root); src/billing/a.rs => more people (@alice + @root)
    assert!(out.contains("same approvers"), "{out}");
    assert!(out.contains("1 files: more people can approve"), "{out}");
    assert!(gh_repo.path.join("src/billing/OWNERS").exists());

    // 3. Migrate from Codeowners Plus.
    let cop_repo = Repo::new();
    cop_repo.write(
        "codeowners.toml",
        "ignore = [\"docs\"]\nallow_self_approval = true\n",
    );
    cop_repo.write(".codeowners", "* @root\n&*.lock @sec\n");
    cop_repo.write("src/.codeowners", "*.rs @rust-team\n");
    cop_repo.write("docs/guide.md", "doc\n");
    cop_repo.write("src/lib.rs", "lib\n");
    cop_repo.write("Cargo.lock", "lock\n");
    cop_repo.track_all();

    let res_cop = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&cop_repo.path)
        .args(["init", "--from", "codeowners-plus"])
        .output()
        .unwrap();
    assert!(
        res_cop.status.success(),
        "{}",
        String::from_utf8_lossy(&res_cop.stderr)
    );
    let out_cop = String::from_utf8_lossy(&res_cop.stdout);
    let err_cop = String::from_utf8_lossy(&res_cop.stderr);
    assert!(err_cop.contains("has no equivalent in OWNERS"), "{err_cop}");
    assert!(
        out_cop.contains("more people can approve") || out_cop.contains("same approvers"),
        "{out_cop}"
    );
    assert!(cop_repo.path.join("src/OWNERS").exists());
    assert!(cop_repo.path.join("OWNERS").exists());
}
