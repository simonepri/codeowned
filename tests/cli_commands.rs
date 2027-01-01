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

#[test]
fn lint_catches_errors_unowned_config_and_warns_on_cycles() {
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

    // owners.toml with no owner fails lint.
    repo.write("OWNERS", "per-file sub/*.rs=@alice\n");
    repo.write("owners.toml", "unowned = \"allow\"\n");
    let no_cfg_owner = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&repo.path)
        .args(["lint"])
        .output()
        .unwrap();
    assert!(!no_cfg_owner.status.success());
    assert!(String::from_utf8_lossy(&no_cfg_owner.stderr)
        .contains("owners.toml itself must have an owner"));

    // Bad line fails lint.
    repo.write("OWNERS", "@root\n");
    repo.write("sub/OWNERS", "bad line here\n");
    let bad = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&repo.path)
        .args(["lint"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("sub/OWNERS:1"));

    // A6 / F9 N17: unmapped email fails lint.
    repo.write("sub/OWNERS", "unmapped@example.com\n");
    let unmapped = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&repo.path)
        .args(["lint"])
        .output()
        .unwrap();
    assert!(!unmapped.status.success());
    assert!(String::from_utf8_lossy(&unmapped.stderr).contains("unmapped@example.com"));
}

#[test]
fn deleted_tracked_owners_file_is_treated_as_missing_on_checkout() {
    let repo = Repo::new();
    repo.write("OWNERS", "@root1\n@root2\n");
    repo.write("sub/OWNERS", "set noparent\n@sub1\n");
    repo.write("sub/file.rs", "fn f() {}\n");
    repo.track_all();

    // Delete tracked sub/OWNERS in the working tree without committing.
    fs::remove_file(repo.path.join("sub/OWNERS")).unwrap();

    let who_out = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&repo.path)
        .args(["who", "sub/file.rs"])
        .output()
        .unwrap();
    assert!(
        who_out.status.success(),
        "{}",
        String::from_utf8_lossy(&who_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&who_out.stdout);
    assert!(stdout.contains("@root1"), "{stdout}");
    assert!(!stdout.contains("@sub1"), "{stdout}");

    let lint_out = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&repo.path)
        .args(["lint"])
        .output()
        .unwrap();
    assert!(
        lint_out.status.success(),
        "{}",
        String::from_utf8_lossy(&lint_out.stderr)
    );
}

#[test]
fn lint_reports_files_that_change_nothing_and_unexplained_noparent() {
    let repo = Repo::new();
    repo.write("OWNERS", "@alice\n@bob\nper-file *.md=*\n");
    repo.write(
        "a/b/OWNERS",
        "# Same as above.\nper-file *.md = *\n@bob\n@alice\n",
    );
    repo.write("c/OWNERS", "@alice\n");
    repo.write("d/OWNERS", "set noparent\n@alice\n@bob\n");
    repo.write("e/OWNERS", "@carol\nfile:LEAD_OWNERS\n");
    repo.write("e/LEAD_OWNERS", "@alice\n");
    repo.write("e/f/OWNERS", "@carol\nfile:LEAD_OWNERS\n");
    repo.write("e/f/LEAD_OWNERS", "@bob\n");
    repo.track_all();
    let out = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .arg("lint")
        .current_dir(&repo.path)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "error: a/b/OWNERS: has the same rules as OWNERS, which already covers this folder; remove it\n\
         error: d/OWNERS:1: add a comment that says why parent owners can't approve here\n"
    );
}
