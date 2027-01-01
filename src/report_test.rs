use std::collections::BTreeSet;

use super::*;
use crate::core::verdict::{FileDecision, FileState, OverallStatus, OwnerTarget, Verdict};

fn make_file(path: &str, state: FileState) -> FileDecision {
    FileDecision {
        path: path.into(),
        state,
        direct_owners: BTreeSet::new(),
        parent_owners: BTreeSet::new(),
        direct_approvers: BTreeSet::new(),
        parent_approvers: BTreeSet::new(),
        author_approved: false,
        change_requesters: BTreeSet::new(),
        outdated_approvers: BTreeSet::new(),
        wildcard_or_unowned_allowed: false,
        needs_parent: false,
    }
}

fn users(items: &[&str]) -> BTreeSet<OwnerTarget> {
    items
        .iter()
        .map(|s| OwnerTarget::User((*s).to_string()))
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn snapshot_waiting_with_changes_requested_and_mentions() {
    let mut billing = make_file("src/billing/a.rs", FileState::ChangesRequested);
    billing.direct_owners = users(&["alice", "bob"]);
    billing.parent_owners = users(&["dave"]);
    billing.change_requesters = set(&["bob"]);

    let mut auth = make_file("src/auth/login.rs", FileState::NeedsApproval);
    auth.direct_owners = users(&["frank"]);
    auth.parent_owners = users(&["dave"]);

    let mut search = make_file("src/search/index.rs", FileState::ApprovedDirect);
    search.direct_owners = users(&["carol"]);
    search.parent_owners = users(&["dave"]);
    search.direct_approvers = set(&["carol"]);
    search.parent_approvers = set(&["dave"]);

    let verdict = Verdict {
        status: OverallStatus::Waiting,
        files: vec![billing, auth, search],
        user_requests: BTreeSet::from(["alice".into(), "frank".into()]),
        team_requests: BTreeSet::new(),
        warnings: vec![],
        self_approval_note: None,
    };

    assert_eq!(
        headline_text(&verdict),
        "2 of 3 files still need an owner's approval"
    );
    let md = format_verdict_comment(&verdict, "author");
    insta::assert_snapshot!(md, @r"
    <!-- codeowned:marker -->
    ### ⏳ 2 of 3 files still need an owner's approval

    | | Files | Direct owners | Approvers |
    |---|---|---|---|
    | ❌ | `src/billing/a.rs` | @alice, bob | None yet, changes requested by bob |
    | ⏳ | `src/auth/login.rs` | @frank | None yet |
    | ✅ | `src/search/index.rs` | carol | carol, dave (parent) |

    <details>
    <summary>Parent owners who can approve</summary>

    dave

    </details>

    <details>
    <summary>All changed files</summary>

    - ❌ `src/billing/a.rs`
    - ⏳ `src/auth/login.rs`
    - ✅ `src/search/index.rs`

    </details>
    ");
}

#[test]
fn snapshot_approved_parent_only() {
    let mut b1 = make_file("src/billing/a.rs", FileState::ApprovedParentOnly);
    b1.direct_owners = users(&["alice", "bob"]);
    b1.parent_owners = users(&["dave"]);
    b1.parent_approvers = set(&["dave"]);

    let mut b2 = b1.clone();
    b2.path = "src/billing/b.rs".into();

    let mut search = make_file("src/search/q.rs", FileState::ApprovedDirect);
    search.direct_owners = users(&["carol"]);
    search.parent_owners = users(&["dave"]);
    search.direct_approvers = set(&["carol"]);
    search.parent_approvers = set(&["dave"]);

    let verdict = Verdict {
        status: OverallStatus::ApprovedParentOnly,
        files: vec![b1, b2, search],
        user_requests: BTreeSet::new(),
        team_requests: BTreeSet::new(),
        warnings: vec![],
        self_approval_note: None,
    };

    assert_eq!(
        headline_text(&verdict),
        "Approved, but 2 of 3 files have no direct owner approval"
    );
    let md = format_verdict_comment(&verdict, "author");
    insta::assert_snapshot!(md, @r"
    <!-- codeowned:marker -->
    ### 🟡 Approved, but 2 of 3 files have no direct owner approval
    The ownership check passes. If you can, wait for a direct owner of each 🟡 row.

    | | Files | Direct owners | Approvers |
    |---|---|---|---|
    | 🟡 | `src/billing/` (2 files) | alice, bob | dave (parent) |
    | ✅ | `src/search/q.rs` | carol | carol, dave (parent) |

    <details>
    <summary>Parent owners who can approve</summary>

    dave

    </details>

    <details>
    <summary>All changed files</summary>

    - 🟡 `src/billing/a.rs`
    - 🟡 `src/billing/b.rs`
    - ✅ `src/search/q.rs`

    </details>
    ");
}

#[test]
fn snapshot_approved_by_author() {
    let mut f = make_file("src/lib.rs", FileState::ApprovedDirect);
    f.author_approved = true;

    let verdict = Verdict {
        status: OverallStatus::Approved,
        files: vec![f],
        user_requests: BTreeSet::new(),
        team_requests: BTreeSet::new(),
        warnings: vec![],
        self_approval_note: None,
    };

    assert_eq!(headline_text(&verdict), "Approved by owners");
    let md = format_verdict_comment(&verdict, "carol");
    insta::assert_snapshot!(md, @r"
    <!-- codeowned:marker -->
    ### ✅ Approved by owners

    | | Files | Direct owners | Approvers |
    |---|---|---|---|
    | ✅ | `src/lib.rs` | carol (author) | carol (author) |

    <details>
    <summary>All changed files</summary>

    - ✅ `src/lib.rs`

    </details>
    ");
}

#[test]
fn snapshot_error_comment_uses_code_span_escaping() {
    let md = format_error_comment("src/`evil`/OWNERS:1: bad | <!-- injected -->\nline2");
    insta::assert_snapshot!(md, @r"
    <!-- codeowned:marker -->
    ### ❌ Couldn't check ownership

    `src/'evil'/OWNERS:1: bad \| <!-- injected --> line2`
    ");
}

#[test]
fn row_names_owners_who_approved_an_earlier_version() {
    let mut file = make_file("db/a.sql", FileState::NeedsApproval);
    file.direct_owners = users(&["alice"]);
    file.outdated_approvers = set(&["alice"]);
    let verdict = Verdict {
        status: OverallStatus::Waiting,
        files: vec![file],
        user_requests: set(&["alice"]),
        team_requests: BTreeSet::new(),
        warnings: vec![],
        self_approval_note: None,
    };
    let comment = format_verdict_comment(&verdict, "author");
    let row = "| \u{23f3} | `db/a.sql` | @alice | None yet, earlier version approved by alice |";
    assert!(comment.contains(row), "{comment}");
}
