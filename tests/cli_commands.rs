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
    let init_out = String::from_utf8_lossy(&res.stdout);
    assert!(
        init_out.contains("next: add at least one owner to OWNERS, then run `codeowned lint`"),
        "{init_out}"
    );
    assert!(fresh.path.join("owners.toml").exists());
    assert!(fresh.path.join("OWNERS").exists());
    let owners_yml = fs::read_to_string(fresh.path.join(".github/workflows/owners.yml")).unwrap();
    assert!(owners_yml.contains("concurrency:"), "{owners_yml}");
    assert!(
        owners_yml.contains("owners-${{ github.event.pull_request.head.sha || github.event.workflow_run.head_sha }}"),
        "{owners_yml}"
    );
    assert!(
        owners_yml.contains("cancel-in-progress: false"),
        "{owners_yml}"
    );
    assert!(fresh
        .path
        .join(".github/workflows/owners-review.yml")
        .exists());

    // A3: fresh empty OWNERS fails lint until at least one owner is added.
    let fresh_lint = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&fresh.path)
        .args(["lint"])
        .output()
        .unwrap();
    assert!(!fresh_lint.status.success());
    assert!(String::from_utf8_lossy(&fresh_lint.stderr).contains("has no rules"));

    // CODEOWNERS `/src`, `docs/` (any depth), `docs/*`, `rulesync/**`, `/a/b/c.json`, `src/**/x.rs`.
    let gh_repo = Repo::new();
    gh_repo.write(
        ".github/CODEOWNERS",
        "* @root\n/src @src-owner\ndocs/ @docs-owner\ndocs/* @top-doc\nrulesync/** @sync\n/a/b/c.json @cfg\nsrc/**/x.rs @x-owner\n",
    );
    gh_repo.write("src/a.rs", "fn a() {}\n");
    gh_repo.write("a/docs/nested.md", "nested\n");
    gh_repo.write("docs/top.md", "top\n");
    gh_repo.write("docs/deep/sub.md", "sub\n");
    gh_repo.write("rulesync/sub/rule.md", "rule\n");
    gh_repo.write("a/b/c.json", "{}\n");
    gh_repo.write("src/x.rs", "fn x() {}\n");
    gh_repo.write("src/nested/x.rs", "fn x2() {}\n");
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
    let workflows = gh_repo.path.join(".github/workflows");
    assert!(workflows.join("owners.yml").exists() && workflows.join("owners-review.yml").exists());
    // A6: generated owners.toml does not emit `identity = "github"`.
    let gen_toml = fs::read_to_string(gh_repo.path.join("owners.toml")).unwrap();
    assert!(!gen_toml.contains("identity"), "{gen_toml}");
    // B1: rulesync/** -> rulesync/OWNERS global owner; /a/b/c.json -> a/b/OWNERS per-file c.json.
    let rulesync_owners = fs::read_to_string(gh_repo.path.join("rulesync/OWNERS")).unwrap();
    assert!(rulesync_owners.contains("@sync\n"), "{rulesync_owners}");
    assert!(!rulesync_owners.contains("per-file"), "{rulesync_owners}");
    let ab_owners = fs::read_to_string(gh_repo.path.join("a/b/OWNERS")).unwrap();
    assert_eq!(ab_owners.trim(), "per-file c.json=@cfg");
    // B2: src/**/x.rs -> src/OWNERS `per-file x.rs=@x-owner`, covering both direct and nested x.rs.
    let src_owners = fs::read_to_string(gh_repo.path.join("src/OWNERS")).unwrap();
    assert!(
        src_owners.contains("per-file x.rs=@x-owner"),
        "{src_owners}"
    );

    let out = String::from_utf8_lossy(&res.stdout);
    // B6: grouped delta format.
    assert!(
        out.contains("1 files: @src-owner -> @root, @src-owner\n    src/a.rs"),
        "{out}"
    );
    assert!(out.contains("1 files: @docs-owner ->"), "{out}");
    assert!(out.contains("1 files: @top-doc ->"), "{out}");
}

#[test]
fn init_codeowners_plus_handles_globs_ignores_unowned_and_dropped_second_approvals() {
    let cop_repo = Repo::new();
    cop_repo.write(
        "codeowners.toml",
        "ignore = [\"ignored\", \"*.gen.rs\", \"**/*.mock.rs\"]\nallow_self_approval = true\n",
    );
    cop_repo.write(
        ".codeowners",
        "*.md @root-md\n/rulesync/** @sync\n/a/b/c.json @cfg\n&*.lock @sec\n",
    );
    cop_repo.write("src/.codeowners", "*.rs @rust-team\n**/nested/*.ts @ts\n");
    cop_repo.write("ignored/guide.md", "doc\n");
    cop_repo.write("ignored_sibling/guide.md", "doc\n");
    cop_repo.write("top.gen.rs", "gen\n");
    cop_repo.write("src/gen.gen.rs", "gen\n");
    cop_repo.write("src/x.mock.rs", "mock\n");
    cop_repo.write("src/lib.rs", "lib\n");
    cop_repo.write("src/sub/deep.md", "deep\n");
    cop_repo.write("src/nested/app.ts", "ts\n");
    cop_repo.write("src/deep/nested/mod.ts", "ts\n");
    cop_repo.write("rulesync/a.md", "rule\n");
    cop_repo.write("a/b/c.json", "{}\n");
    cop_repo.write("Cargo.lock", "lock\n");
    cop_repo.write("unowned.txt", "txt\n");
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
    // B1: ignore = ["ignored"] becomes ignored/OWNERS with `*`, no per-file rule in root OWNERS.
    assert_eq!(
        fs::read_to_string(cop_repo.path.join("ignored/OWNERS"))
            .unwrap()
            .trim(),
        "*"
    );
    let root_owners = fs::read_to_string(cop_repo.path.join("OWNERS")).unwrap();
    assert!(!root_owners.contains("ignored"), "{root_owners}");
    assert!(root_owners.contains("per-file *.gen.rs=*"), "{root_owners}");
    assert!(
        root_owners.contains("per-file *.mock.rs=*"),
        "{root_owners}"
    );
    assert_eq!(
        fs::read_to_string(cop_repo.path.join("rulesync/OWNERS"))
            .unwrap()
            .trim(),
        "@sync"
    );
    assert_eq!(
        fs::read_to_string(cop_repo.path.join("a/b/OWNERS"))
            .unwrap()
            .trim(),
        "per-file c.json=@cfg"
    );
    // B2: src/.codeowners `**/nested/*.ts` normalizes to `nested/*.ts`.
    let src_owners = fs::read_to_string(cop_repo.path.join("src/OWNERS")).unwrap();
    assert!(
        src_owners.contains("per-file nested/*.ts=@ts"),
        "{src_owners}"
    );

    let out = String::from_utf8_lossy(&res.stdout);
    // B3: unowned files (unowned.txt, Cargo.lock) and ignored files (top.gen.rs, src/x.mock.rs) had `*` before.
    assert!(!out.contains("(none)"), "{out}");
    // B3: src/gen.gen.rs did NOT match root-anchored `*.gen.rs` before, while src/x.mock.rs matched `**/*.mock.rs`.
    assert!(
        out.contains("1 files: @rust-team -> *\n    src/gen.gen.rs"),
        "{out}"
    );
    // B3 & B6: `ignored_sibling/guide.md` (raw prefix `ignored`) and `src/sub/deep.md` grouped under `* -> @root-md`.
    assert!(
        out.contains("  2 files: * -> @root-md\n    ignored_sibling/guide.md\n    src/sub/deep.md"),
        "{out}"
    );
    // B4: second required approval dropped for `&*.lock @sec`.
    assert!(
        out.contains("1 files: a second required approval is dropped:\n  Cargo.lock"),
        "{out}"
    );
}

#[test]
fn init_migration_groups_repeated_deltas_and_fails_on_unreadable_source() {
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
    assert!(out.contains("60 files: more people can approve:"), "{out}");
    assert!(out.contains("  60 files: @sub -> @root, @sub\n"), "{out}");
    for i in 0..60 {
        assert!(
            out.contains(&format!("    sub/f{i:02}.rs")),
            "missing f{i:02} in:\n{out}"
        );
    }

    // B5: unreadable (directory instead of regular file) source fails instead of skipping.
    let bad_repo = Repo::new();
    fs::create_dir_all(bad_repo.path.join(".github/CODEOWNERS")).unwrap();
    bad_repo.write("a.txt", "a\n");
    bad_repo.track_all();
    let err = CargoCmd::cargo_bin("codeowned")
        .unwrap()
        .current_dir(&bad_repo.path)
        .args(["init", "--from", "codeowners"])
        .output()
        .unwrap();
    assert!(!err.status.success());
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
