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
    }];
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
        },
    ];
    let v2 = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
        },
        ReviewInput {
            reviewer: "alice".into(),
            decision: ReviewDecision::Commented,
            has_write_access: true,
            files_at_commit: files_set(&["a.rs"]),
        },
    ];
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
    });
    let v_cr = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
    });
    let v_dis = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
    }];
    let access_set = access(&["alice", "bob", "author"]);
    let v = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
    }];
    let v_lost = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
