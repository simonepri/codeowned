use super::*;
use crate::core::ownership::MemoryFiles;

fn access(users: &[&str]) -> BTreeMap<String, bool> {
    users
        .iter()
        .map(|u| (u.to_ascii_lowercase(), true))
        .collect()
}

fn files_set(paths: &[&str]) -> Option<BTreeSet<String>> {
    Some(paths.iter().map(|s| s.to_string()).collect())
}

#[test]
fn direct_parent_and_author_ownership_states() {
    let mut files = MemoryFiles::default();
    files.insert("OWNERS", "@dave\n@erin\n");
    files.insert("src/billing/OWNERS", "@alice\n@bob\n");
    files.insert("src/search/OWNERS", "@carol\n");

    let cfg = Config::default();
    let changed = vec![
        "src/billing/a.rs".into(),
        "src/billing/b.rs".into(),
        "src/search/c.rs".into(),
    ];
    let access_map = access(&["alice", "bob", "carol", "dave", "erin", "author"]);
    let teams = BTreeMap::new();

    // Parent owner approved only -> billing is ApprovedParentOnly, search NeedsApproval
    // (when dave's approval only covered billing).
    let reviews = vec![ReviewInput {
        reviewer: "dave".into(),
        decision: ReviewDecision::Approved,
        has_write_access: true,
        files_at_commit: files_set(&["src/billing/a.rs", "src/billing/b.rs"]),
    }];
    let v = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert_eq!(v.files[0].state, FileState::ApprovedParentOnly);
    assert_eq!(v.files[2].state, FileState::NeedsApproval);
    assert_eq!(v.review_requests, BTreeSet::from(["carol".into()]));

    // Direct owner carol approves -> ApprovedParentOnly overall (passes!).
    let reviews2 = vec![
        reviews[0].clone(),
        ReviewInput {
            reviewer: "Carol".into(), // case-insensitive login check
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
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews2,
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v2.status, OverallStatus::ApprovedParentOnly);
    assert_eq!(v2.files[2].state, FileState::ApprovedDirect);
}

#[test]
fn review_decision_edge_cases_latest_wins_and_comment_does_not_cancel() {
    let mut files = MemoryFiles::default();
    files.insert("OWNERS", "@alice\n@bob\n");
    let cfg = Config::default();
    let changed = vec!["a.rs".into()];
    let access_map = access(&["alice", "bob", "author"]);
    let teams = BTreeMap::new();

    // Approve -> Comment -> stays Approved.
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
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Approved);

    // Approve -> ChangesRequested -> ChangesRequested wins.
    let mut reviews_cr = reviews.clone();
    reviews_cr.push(ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::ChangesRequested,
        has_write_access: true,
        files_at_commit: files_set(&["a.rs"]),
    });
    let v_cr = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews_cr,
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v_cr.status, OverallStatus::Waiting);
    assert_eq!(v_cr.files[0].state, FileState::ChangesRequested);

    // Approve -> Dismissed -> NeedsApproval.
    let mut reviews_dis = reviews;
    reviews_dis.push(ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Dismissed,
        has_write_access: true,
        files_at_commit: files_set(&["a.rs"]),
    });
    let v_dis = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews_dis,
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v_dis.status, OverallStatus::Waiting);
    assert_eq!(v_dis.files[0].state, FileState::NeedsApproval);
}

#[test]
fn files_added_after_approval_and_lost_write_access_do_not_count() {
    let mut files = MemoryFiles::default();
    files.insert("OWNERS", "@alice\n@bob\n");
    let cfg = Config::default();
    let changed = vec!["a.rs".into(), "b.rs".into()];
    let teams = BTreeMap::new();

    // alice approved when only a.rs existed.
    let reviews = vec![ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Approved,
        has_write_access: true,
        files_at_commit: files_set(&["a.rs"]),
    }];
    let access_map = access(&["alice", "bob", "author"]);
    let v = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v.files[0].state, FileState::ApprovedDirect);
    assert_eq!(v.files[1].state, FileState::NeedsApproval);

    // alice lost write access -> approval ignored with warning.
    let lost_access = access(&["bob", "author"]);
    let reviews_lost = vec![ReviewInput {
        reviewer: "alice".into(),
        decision: ReviewDecision::Approved,
        has_write_access: false,
        files_at_commit: files_set(&["a.rs", "b.rs"]),
    }];
    let v_lost = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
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
fn all_owners_gone_stays_blocked_even_when_unowned_allow() {
    let mut files = MemoryFiles::default();
    files.insert("OWNERS", "@departed\n");
    let cfg = Config::parse("unowned = \"allow\"\n").unwrap();
    let changed = vec!["a.rs".into()];
    let access_map = BTreeMap::new();
    let teams = BTreeMap::new();

    let v = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert_eq!(v.files[0].state, FileState::NeedsApproval);
}

#[test]
fn wildcard_needs_no_approval_and_teams_and_noparent_warnings_work() {
    let mut files = MemoryFiles::default();
    files.insert("OWNERS", "set noparent\n@my-org/team\n");
    files.insert("sub/OWNERS", "per-file *.md=*\n");
    let cfg = Config::default();
    let changed = vec!["sub/doc.md".into(), "sub/code.rs".into()];
    let access_map = access(&["alice", "author"]);
    let mut teams = BTreeMap::new();
    teams.insert("my-org/team".into(), vec!["alice".into()]);

    let v = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v.files[0].state, FileState::ApprovedDirect);
    assert_eq!(v.files[1].state, FileState::NeedsApproval);
    assert_eq!(v.review_requests, BTreeSet::from(["alice".into()]));
    assert!(v
        .warnings
        .iter()
        .any(|w| w.contains("set noparent") && w.contains("only 1 owner(s)")));

    // Unreadable team fails the check and names the team.
    let empty_teams = BTreeMap::new();
    let err = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &empty_teams,
        write_access: &access_map,
    })
    .unwrap_err();
    assert!(err.contains("@my-org/team"));
}

#[test]
fn direct_owners_skips_layer_that_only_names_author_when_self_approval_disabled() {
    let mut files = MemoryFiles::default();
    files.insert("OWNERS", "@parent\n");
    files.insert("sub/OWNERS", "@author\n");
    let cfg = Config::default();
    let changed = vec!["sub/a.rs".into()];
    let access_map = access(&["author", "parent"]);
    let teams = BTreeMap::new();

    // When self-approval is disabled, @parent becomes the direct owner because sub/OWNERS only
    // names @author.
    let v = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: false,
        self_approval_note: Some("another user pushed".into()),
        reviews: &[],
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v.status, OverallStatus::Waiting);
    assert_eq!(v.files[0].direct_owners, BTreeSet::from(["parent".into()]));
    assert!(v.files[0].parent_owners.is_empty());

    // When self-approval is enabled, author satisfies it immediately.
    let v_self = evaluate(EvaluateInput {
        config: &cfg,
        reader: &files,
        changed_files: &changed,
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &[],
        team_members: &teams,
        write_access: &access_map,
    })
    .unwrap();
    assert_eq!(v_self.status, OverallStatus::Approved);
    assert!(v_self.files[0].author_approved);
}
