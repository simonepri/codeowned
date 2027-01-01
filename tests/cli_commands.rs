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
        .args(["who", "api.rs", "../other.rs", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let files: Vec<serde_json::Value> = String::from_utf8(json_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["path"], "src/billing/api.rs");
    assert_eq!(files[0]["owners"][0]["owner"], "@alice");
    assert_eq!(files[1]["path"], "src/other.rs");
    assert_eq!(files[1]["owners"][0]["owner"], "@root");
}
