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
fn lint_catches_errors_unowned_config_and_warns_on_cycles_and_slash_globs() {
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
}

#[test]
fn init_fresh_and_codeowners_migration_globs_and_comparison() {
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

    // B12: CODEOWNERS `/src` (no trailing slash), `docs/` (any depth), `docs/*` (direct children only).
    let gh_repo = Repo::new();
    gh_repo.write(
        ".github/CODEOWNERS",
        "* @root\n/src @src-owner\ndocs/ @docs-owner\ndocs/* @top-doc\n",
    );
    gh_repo.write("src/a.rs", "fn a() {}\n");
    gh_repo.write("a/docs/nested.md", "nested\n");
    gh_repo.write("docs/top.md", "top\n");
    gh_repo.write("docs/deep/sub.md", "sub\n");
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
    // `src/a.rs` matched `/src @src-owner` before; after inheritance includes `@root`.
    assert!(
        out.contains("src/a.rs: @src-owner -> @root, @src-owner"),
        "{out}"
    );
    // `docs/deep/sub.md` matched `docs/` (`@docs-owner`), NOT `docs/*` (`@top-doc`).
    assert!(out.contains("docs/deep/sub.md: @docs-owner ->"), "{out}");
    // `docs/top.md` matched `docs/*` (`@top-doc`) last.
    assert!(out.contains("docs/top.md: @top-doc ->"), "{out}");
}

#[test]
fn init_codeowners_plus_uses_non_any_depth_globs_for_before_comparison() {
    let cop_repo = Repo::new();
    cop_repo.write(
        "codeowners.toml",
        "ignore = [\"ignored\"]\nallow_self_approval = true\n",
    );
    cop_repo.write(".codeowners", "* @root\n*.md @root-md\n&*.lock @sec\n");
    cop_repo.write("src/.codeowners", "*.rs @rust-team\n");
    cop_repo.write("ignored/guide.md", "doc\n");
    cop_repo.write("src/lib.rs", "lib\n");
    cop_repo.write("src/sub/deep.md", "deep\n");
    cop_repo.track_all();

    let res = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&cop_repo.path)
        .args(["init", "--from", "codeowners-plus"])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let out = String::from_utf8_lossy(&res.stdout);
    let err = String::from_utf8_lossy(&res.stderr);
    assert!(err.contains("has no equivalent in OWNERS"), "{err}");
    // In Codeowners Plus, root `.codeowners` `*.md` does NOT match `src/sub/deep.md` (not any-depth),
    // so before was `@root` fallback while after (find-owners `per-file *.md`) adds `@root-md`.
    assert!(
        out.contains("src/sub/deep.md: @root -> @root, @root-md"),
        "{out}"
    );
}

#[test]
fn init_migration_prints_all_differences_over_50() {
    let diff_repo = Repo::new();
    diff_repo.write(".github/CODEOWNERS", "* @root\n/sub/* @sub\n");
    for i in 0..60 {
        diff_repo.write(&format!("sub/f{i:02}.rs"), "fn f() {}\n");
    }
    diff_repo.track_all();
    let res = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&diff_repo.path)
        .args(["init", "--from", "codeowners"])
        .output()
        .unwrap();
    assert!(res.status.success());
    let out = String::from_utf8_lossy(&res.stdout);
    assert!(out.contains("60 files: more people can approve"), "{out}");
    for i in 0..60 {
        assert!(
            out.contains(&format!("sub/f{i:02}.rs:")),
            "missing f{i:02} in:\n{out}"
        );
    }
}
