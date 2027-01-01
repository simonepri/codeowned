//! Loads and parses the ownership files of real repositories, the same way `codeowned check` does.
//!
//! These tests need network access, so they don't run in normal CI:
//!
//! ```sh
//! cargo smoke                                        # all repositories below
//! cargo smoke chromium                               # only Chromium
//! SMOKE_REPO=my-org/my-repo cargo smoke given_repo   # any public GitHub repository
//! ```

use std::process::Command;
use std::time::Instant;

use codeowned::core::files::FileEntry;
use codeowned::core::owners_file;
use codeowned::git::{remote_url, BareRepo};

/// Checks that every ownership file on the default branch of `repo` parses.
fn check_repo(repo: &str) {
    let remote = remote_url(repo).unwrap();
    let refs = Command::new("git")
        .args(["ls-remote", &remote, "HEAD"])
        .output()
        .unwrap();
    let refs = String::from_utf8(refs.stdout).unwrap();
    let commit = refs.split('\t').next().unwrap();

    let start = Instant::now();
    let bare = BareRepo::init("").unwrap();
    bare.fetch_commits(&remote, &[commit]).unwrap();
    let files = bare.load_from_commit(&remote, commit).unwrap();
    let load_time = start.elapsed();

    let (mut parsed, mut cross_repository, mut errors) = (0, 0, Vec::new());
    let start = Instant::now();
    for (path, entry) in files.iter().filter(|(path, _)| *path != "owners.toml") {
        match entry {
            FileEntry::NotRegular(kind) => errors.push(format!("{path}: is a {kind}")),
            FileEntry::Regular(text) => match owners_file::parse(path, text) {
                Ok(_) => parsed += 1,
                // Gerrit can import owners from another repository. GitHub has no equivalent.
                Err(err) if err.to_string().contains("cross-repository") => cross_repository += 1,
                Err(err) => errors.push(err.to_string()),
            },
        }
    }
    eprintln!(
        "{repo}: {parsed} files parsed in {:.0?}, {cross_repository} import from another repository, loaded in {load_time:.1?}",
        start.elapsed(),
    );
    assert!(parsed > 0, "{repo} has no ownership files");
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
#[ignore]
fn chromium() {
    check_repo("chromium/chromium");
}

#[test]
#[ignore]
fn v8() {
    check_repo("v8/v8");
}

#[test]
#[ignore]
fn android() {
    check_repo("aosp-mirror/platform_frameworks_base");
}

#[test]
#[ignore]
fn given_repo() {
    if let Ok(repo) = std::env::var("SMOKE_REPO") {
        check_repo(&repo);
    }
}
