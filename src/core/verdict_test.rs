use super::*;
use crate::core::files::OwnershipFiles;

fn access(users: &[&str]) -> HashSet<String> {
    users.iter().map(|u| u.to_string()).collect()
}

fn files_set(paths: &[&str]) -> Option<BTreeSet<String>> {
    Some(paths.iter().map(|s| s.to_string()).collect())
}

#[test]
fn direct_parent_and_author_ownership_states() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@dave\n@erin\n");
    files.insert_regular("src/billing/OWNERS", "@alice\n@bob\n");
    files.insert_regular("src/search/OWNERS", "@carol\n");

    let cfg = Config::default();
    let changed = vec![
        "src/billing/a.rs".into(),
        "src/billing/b.rs".into(),
        "src/search/c.rs".into(),
    ];
    let access_set = access(&["alice", "bob", "carol", "dave", "erin", "author"]);
    let teams = BTreeMap::new();

    let reviews = vec![ReviewInput {
        reviewer: "dave".into(),
        decision: ReviewDecision::Approved,
        has_write_access: true,
        files_at_commit: files_set(&["src/billing/a.rs", "src/billing/b.rs"]),
        changed_since: BTreeSet::new(),
    }];
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert_eq!(v.files[0].state, FileState::ApprovedParentOnly);
    assert_eq!(v.files[2].state, FileState::NeedsApproval);
    assert_eq!(v.user_requests, BTreeSet::from(["carol".into()]));

    let reviews2 = vec![
        reviews[0].clone(),
        ReviewInput {
            reviewer: "carol".into(),
            decision: ReviewDecision::Approved,
            has_write_access: true,
            files_at_commit: files_set(&[
                "src/billing/a.rs",
                "src/billing/b.rs",
                "src/search/c.rs",
            ]),
            changed_since: BTreeSet::new(),
        },
    ];
    let v2 = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews2,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v2.status, OverallStatus::ApprovedParentOnly);
    assert_eq!(v2.files[2].state, FileState::ApprovedDirect);
}

#[test]
fn review_decision_edge_cases_latest_wins_and_comment_does_not_cancel() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@alice\n@bob\n");
    let cfg = Config::default();
    let changed = vec!["a.rs".into()];
    let access_set = access(&["alice", "bob", "author"]);
    let teams = BTreeMap::new();

    let reviews = vec![
        ReviewInput {
            reviewer: "alice".into(),
            decision: ReviewDecision::Approved,
            has_write_access: true,
            files_at_commit: files_set(&["a.rs"]),
            changed_since: BTreeSet::new(),
        },
        ReviewInput {
            reviewer: "alice".into(),
            decision: ReviewDecision::Commented,
            has_write_access: true,
            files_at_commit: files_set(&["a.rs"]),
            changed_since: BTreeSet::new(),
        },
    ];
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Approved);

    let mut reviews_cr = reviews.clone();
    reviews_cr.push(ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::ChangesRequested,
        has_write_access: true,
        files_at_commit: files_set(&["a.rs"]),
        changed_since: BTreeSet::new(),
    });
    let v_cr = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews_cr,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v_cr.status, OverallStatus::Waiting);
    assert_eq!(v_cr.files[0].state, FileState::ChangesRequested);

    let mut reviews_dis = reviews;
    reviews_dis.push(ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Dismissed,
        has_write_access: true,
        files_at_commit: files_set(&["a.rs"]),
        changed_since: BTreeSet::new(),
    });
    let v_dis = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews_dis,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v_dis.status, OverallStatus::Waiting);
    assert_eq!(v_dis.files[0].state, FileState::NeedsApproval);
}

#[test]
fn files_added_after_approval_and_lost_write_access_do_not_count() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@alice\n@bob\n");
    let cfg = Config::default();
    let changed = vec!["a.rs".into(), "b.rs".into()];
    let teams = BTreeMap::new();

    let reviews = vec![ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Approved,
        has_write_access: true,
        files_at_commit: files_set(&["a.rs"]),
        changed_since: BTreeSet::new(),
    }];
    let access_set = access(&["alice", "bob", "author"]);
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.files[0].state, FileState::ApprovedDirect);
    assert_eq!(v.files[1].state, FileState::NeedsApproval);

    let lost_access = access(&["bob", "author"]);
    let reviews_lost = vec![ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Approved,
        has_write_access: false,
        files_at_commit: files_set(&["a.rs", "b.rs"]),
        changed_since: BTreeSet::new(),
    }];
    let v_lost = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews_lost,
        team_members: &teams,
        write_access: &lost_access,
    })
    .unwrap();
    assert_eq!(v_lost.status, OverallStatus::Waiting);
    assert!(!v_lost.warnings.is_empty());
}

#[test]
fn all_owners_gone_stays_blocked_even_with_default_unowned_allow() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@departed\n");
    let cfg = Config::default(); // unowned = Allow by default
    let changed = vec!["a.rs".into()];
    let access_set = HashSet::new();
    let teams = BTreeMap::new();

    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert_eq!(v.files[0].state, FileState::NeedsApproval);
}

#[test]
fn teams_requested_as_teams_and_parent_noparent_warns_early() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "set noparent\n@my-org/team\n");
    files.insert_regular("sub/OWNERS", "per-file *.md=*\n");
    let cfg = Config::default();
    let changed = vec!["sub/doc.md".into(), "sub/code.rs".into()];
    let access_set = access(&["alice", "author"]);
    let mut teams = BTreeMap::new();
    teams.insert("my-org/team".into(), vec!["alice".into()]);

    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.files[0].state, FileState::ApprovedDirect);
    assert_eq!(v.files[1].state, FileState::NeedsApproval);
    assert!(v.user_requests.is_empty());
    assert_eq!(v.team_requests, BTreeSet::from(["my-org/team".into()]));
    assert!(v
        .warnings
        .iter()
        .any(|w| w.contains("set noparent") && w.contains("only 1 owner(s)")));

    // B7: parent folder set noparent warning fires even when child OWNERS sits below it.
    let mut files_parent = OwnershipFiles::default();
    files_parent.insert_regular("OWNERS", "set noparent\n@alice\n");
    files_parent.insert_regular("sub/OWNERS", "@bob\n");
    let access_parent = access(&["alice", "bob", "author"]);
    let v_parent = evaluate(EvaluateInput {
        config: &cfg,
        files: &files_parent,
        changed_files: &["sub/code.rs".into()],
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_parent,
    })
    .unwrap();
    assert!(v_parent
        .warnings
        .iter()
        .any(|w| w.contains("OWNERS: `set noparent`") && w.contains("only 1 owner(s)")));

    // Unreadable team fails the check and names the team.
    let empty_teams = BTreeMap::new();
    let err = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &empty_teams,
        write_access: &access_set,
    })
    .unwrap_err();
    assert!(err.to_string().contains("@my-org/team"));
}

#[test]
fn direct_owners_skips_layer_that_only_names_author_when_self_approval_disabled() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@parent\n");
    files.insert_regular("sub/OWNERS", "@author\n");
    let cfg = Config::default();
    let changed = vec!["sub/a.rs".into()];
    let access_set = access(&["author", "parent"]);
    let teams = BTreeMap::new();

    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: false,
        self_approval_note: Some("another user pushed".into()),
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert_eq!(
        v.files[0].direct_owners,
        BTreeSet::from([OwnerTarget::User("parent".into())])
    );
    assert!(v.files[0].parent_owners.is_empty());

    let v_self = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v_self.status, OverallStatus::Approved);
    assert!(v_self.files[0].author_approved);
}

#[test]
fn low_noparent_warning_skips_unloaded_team_from_other_rule() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root1\n@root2\n");
    files.insert_regular("unrelated/OWNERS", "set noparent\n@my-org/unloaded\n");
    files.insert_regular("touched/OWNERS", "set noparent\n@alice\n@bob\n");

    let cfg = Config::default();
    let changed = vec!["touched/a.rs".into()];
    let access_set = access(&["alice", "bob", "root1", "root2"]);
    let teams = BTreeMap::new();

    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert!(v.warnings.is_empty(), "{:?}", v.warnings);
}

#[test]
fn team_member_without_write_access_cannot_approve_or_be_requested() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@my-org/devs\n");
    let cfg = Config::default();
    let changed = vec!["a.rs".into()];
    let access_set = access(&["active-member"]);
    let teams = BTreeMap::from([(
        "my-org/devs".into(),
        vec!["active-member".into(), "retired-member".into()],
    )]);

    let reviews = vec![ReviewInput {
        reviewer: "retired-member".into(),
        decision: ReviewDecision::Approved,
        has_write_access: false,
        files_at_commit: files_set(&["a.rs"]),
        changed_since: BTreeSet::new(),
    }];
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert!(v.files[0].direct_approvers.is_empty());
    assert_eq!(v.team_requests, BTreeSet::from(["my-org/devs".into()]));
}

#[test]
fn author_in_team_counts_as_self_approval_and_blocks_when_disabled() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@my-org/devs\n");
    let cfg = Config::default();
    let changed = vec!["a.rs".into()];
    let access_set = access(&["alice", "bob"]);
    let teams = BTreeMap::from([("my-org/devs".into(), vec!["alice".into(), "bob".into()])]);

    let allowed = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "alice",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(allowed.status, OverallStatus::Approved);
    assert!(allowed.files[0].author_approved);

    let blocked = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::new(),
        pr_author: "alice",
        self_approval_allowed: false,
        self_approval_note: Some("push by another user".into()),
        reviews: &[],
        team_members: &teams,
        write_access: &access_set,
    })
    .unwrap();
    assert_eq!(blocked.status, OverallStatus::Waiting);
    assert!(!blocked.files[0].author_approved);
    assert_eq!(
        blocked.team_requests,
        BTreeSet::from(["my-org/devs".into()])
    );
}

/// Evaluates a PR that changes only `path`, with no approvals.
fn status_without_approvals(files: &OwnershipFiles, config: &str, path: &str) -> OverallStatus {
    evaluate(EvaluateInput {
        config: &Config::parse(config).unwrap(),
        files,
        changed_files: &[path.into()],
        added_noparent: &BTreeSet::new(),
        pr_author: "author",
        self_approval_allowed: false,
        self_approval_note: None,
        reviews: &[],
        team_members: &BTreeMap::new(),
        write_access: &access(&["author"]),
    })
    .unwrap()
    .status
}

#[test]
fn unowned_files_pass_or_wait_depending_on_config() {
    let files = OwnershipFiles::default();
    let status = |config| status_without_approvals(&files, config, "a.rs");
    assert_eq!(status("unowned = \"allow\"\n"), OverallStatus::Approved);
    assert_eq!(status("unowned = \"deny\"\n"), OverallStatus::Waiting);
}

#[test]
fn set_noparent_without_owners_waits_instead_of_counting_as_unowned() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_regular("sub/OWNERS", "set noparent\n");
    let status = status_without_approvals(&files, "", "sub/a.rs");
    assert_eq!(status, OverallStatus::Waiting);
}

#[test]
fn approval_of_an_earlier_version_counts_depending_on_config() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@alice\n");
    files.insert_regular("sub/OWNERS", "@bob\n");
    let changed = ["a.rs".to_string(), "b.rs".into(), "sub/OWNERS".into()];
    let review = ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Approved,
        has_write_access: true,
        files_at_commit: Some(BTreeSet::from(changed.clone())),
        changed_since: BTreeSet::from(["a.rs".into(), "sub/OWNERS".into()]),
    };
    let outdated = |config: &str, added_noparent: &[&str]| {
        let verdict = evaluate(EvaluateInput {
            config: &Config::parse(config).unwrap(),
            files: &files,
            changed_files: &changed,
            added_noparent: &added_noparent.iter().map(|s| s.to_string()).collect(),
            pr_author: "author",
            self_approval_allowed: false,
            self_approval_note: None,
            reviews: std::slice::from_ref(&review),
            team_members: &BTreeMap::new(),
            write_access: &access(&["alice", "bob", "author"]),
        })
        .unwrap();
        let waiting = verdict.files.into_iter().filter(|f| !f.state.is_passing());
        waiting
            .map(|f| {
                assert!(f.outdated_approvers.contains("alice"));
                f.path
            })
            .collect::<Vec<_>>()
    };
    assert!(outdated("", &[]).is_empty());
    assert_eq!(
        outdated("reapprove_changed_files = true", &[]),
        ["a.rs", "sub/OWNERS"]
    );
    // Adding `set noparent` after the approval always needs a new one.
    assert_eq!(outdated("", &["sub/OWNERS"]), ["sub/OWNERS"]);
}

#[test]
fn adding_noparent_without_parent_owners_needs_the_usual_owners() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("sub/OWNERS", "@bob\n");
    let changed = ["sub/OWNERS".to_string()];
    let verdict = evaluate(EvaluateInput {
        config: &Config::default(),
        files: &files,
        changed_files: &changed,
        added_noparent: &BTreeSet::from(changed.clone()),
        pr_author: "author",
        self_approval_allowed: false,
        self_approval_note: None,
        reviews: &[],
        team_members: &BTreeMap::new(),
        write_access: &access(&["bob", "author"]),
    })
    .unwrap();
    assert_eq!(verdict.status, OverallStatus::Waiting);
    assert_eq!(verdict.user_requests, BTreeSet::from(["bob".into()]));
}
