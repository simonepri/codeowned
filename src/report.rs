use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::core::verdict::{FileState, OverallStatus, OwnerTarget, Verdict};

pub const COMMENT_MARKER: &str = "<!-- codeowned:marker -->";
const MAX_COMMENT_BYTES: usize = 64_000;
const MAX_VISIBLE_ROWS: usize = 10;

pub fn headline_text(v: &Verdict) -> String {
    let total = v.files.len();
    let waiting = v.files.iter().filter(|f| !f.state.is_passing()).count();
    let p_only = v
        .files
        .iter()
        .filter(|f| f.state == FileState::ApprovedParentOnly)
        .count();
    let noun = if total == 1 { "file" } else { "files" };
    match v.status {
        OverallStatus::Waiting => {
            let verb = if waiting == 1 { "needs" } else { "need" };
            format!("{waiting} of {total} {noun} still {verb} an owner's approval")
        }
        OverallStatus::ApprovedParentOnly => {
            let verb = if p_only == 1 { "has" } else { "have" };
            format!("Approved, but {p_only} of {total} {noun} {verb} no direct owner approval")
        }
        OverallStatus::Approved => "Approved by owners".into(),
    }
}

pub fn format_verdict_comment(v: &Verdict, author: &str) -> String {
    let mut req: BTreeSet<&str> = v.user_requests.iter().map(String::as_str).collect();
    req.extend(v.team_requests.iter().map(String::as_str));
    let icon = match v.status {
        OverallStatus::Waiting => "\u{23f3}",
        OverallStatus::ApprovedParentOnly => "\u{1f7e1}",
        OverallStatus::Approved => "\u{2705}",
    };
    let mut out = format!("{COMMENT_MARKER}\n### {icon} {}\n", headline_text(v));
    if v.status == OverallStatus::ApprovedParentOnly {
        out.push_str("The ownership check passes. If you can, wait for a direct owner of each \u{1f7e1} row.\n");
    }
    if let Some(note) = &v.self_approval_note {
        let _ = writeln!(
            out,
            "\n> Self-approval does not count: `{}`",
            escape_code(note)
        );
    }

    for f in v
        .files
        .iter()
        .filter(|f| f.needs_parent && !f.state.is_passing())
    {
        let _ = writeln!(
            out,
            "\n> `{}` adds `set noparent`, so an owner from a parent folder has to approve it",
            escape_code(&f.path)
        );
    }

    let mut map: BTreeMap<_, Vec<&str>> = BTreeMap::new();
    for f in &v.files {
        let k = (
            f.state,
            &f.direct_owners,
            &f.direct_approvers,
            &f.parent_approvers,
            f.author_approved,
            &f.change_requesters,
            &f.outdated_approvers,
            f.wildcard_or_unowned_allowed,
        );
        map.entry(k).or_default().push(f.path.as_str());
    }
    let groups: Vec<_> = map.into_iter().collect();
    if !groups.is_empty() {
        let hdr = "\n| | Files | Direct owners | Approvers |\n|---|---|---|---|\n";
        out.push_str(hdr);
        for (k, fs) in groups.iter().take(MAX_VISIBLE_ROWS) {
            push_row(&mut out, k, fs, author, &req);
        }
        if groups.len() > MAX_VISIBLE_ROWS {
            let n = groups.len() - MAX_VISIBLE_ROWS;
            let _ = write!(
                out,
                "\n<details>\n<summary>{n} more file group(s)</summary>\n{hdr}"
            );
            for (k, fs) in &groups[MAX_VISIBLE_ROWS..] {
                push_row(&mut out, k, fs, author, &req);
            }
            out.push_str("\n</details>\n");
        }
    }

    let mut parents = BTreeSet::new();
    for f in &v.files {
        for p in &f.parent_owners {
            parents.insert(fmt_name(target_str(p), &req));
        }
    }
    if !parents.is_empty() {
        let joined: Vec<_> = parents.into_iter().collect();
        let _ = write!(
            out,
            "\n<details>\n<summary>Parent owners who can approve</summary>\n\n{}\n\n</details>\n",
            joined.join(", ")
        );
    }
    if !v.warnings.is_empty() {
        out.push_str("\n<details>\n<summary>Warnings</summary>\n\n");
        for w in &v.warnings {
            let _ = writeln!(out, "- `{}`", escape_code(w));
        }
        out.push_str("\n</details>\n");
    }
    if !v.files.is_empty() {
        let mut details = String::from("\n<details>\n<summary>All changed files</summary>\n\n");
        for f in &v.files {
            let _ = writeln!(details, "- {} `{}`", icon_of(f.state), escape_code(&f.path));
        }
        details.push_str("\n</details>\n");
        if out.len() + details.len() <= MAX_COMMENT_BYTES {
            out.push_str(&details);
        } else {
            let fb = format!("\n<details>\n<summary>All changed files ({} files; list omitted to fit size limit)</summary>\n</details>\n", v.files.len());
            if out.len() + fb.len() <= MAX_COMMENT_BYTES {
                out.push_str(&fb);
            }
        }
    }
    truncate(out, MAX_COMMENT_BYTES)
}

pub fn format_error_comment(error: &str) -> String {
    let body = format!(
        "{COMMENT_MARKER}\n### \u{274c} Couldn't check ownership\n\n`{}`\n",
        escape_code(error)
    );
    truncate(body, MAX_COMMENT_BYTES)
}

type Key<'a> = (
    FileState,
    &'a BTreeSet<OwnerTarget>,
    &'a BTreeSet<String>,
    &'a BTreeSet<String>,
    bool,
    &'a BTreeSet<String>,
    &'a BTreeSet<String>,
    bool,
);

fn push_row(out: &mut String, k: &Key<'_>, files: &[&str], author: &str, req: &BTreeSet<&str>) {
    let (state, owners, approvers, p_app, author_ok, reqs, outdated, allow) = k;
    let files_col = if files.len() == 1 {
        format!("`{}`", escape_code(files[0]))
    } else {
        let prefix = common_dir_prefix(files);
        if prefix.is_empty() {
            format!("{} files", files.len())
        } else {
            format!("`{}/` ({} files)", escape_code(&prefix), files.len())
        }
    };
    let direct_col = if *allow {
        "anyone".into()
    } else if owners.is_empty() {
        if *author_ok {
            format!("{author} (author)")
        } else {
            "None".into()
        }
    } else {
        let list: Vec<_> = owners
            .iter()
            .map(|t| fmt_name(target_str(t), req))
            .collect();
        list.join(", ")
    };
    let app_col = if *allow {
        "No review needed".into()
    } else {
        let mut items: Vec<_> = approvers.iter().map(|u| fmt_name(u, req)).collect();
        if *author_ok {
            items.push(format!("{author} (author)"));
        }
        for u in *p_app {
            items.push(format!("{u} (parent)"));
        }
        if !items.is_empty() {
            items.join(", ")
        } else {
            let names = |set: &BTreeSet<String>| Vec::from_iter(set.iter().cloned()).join(", ");
            let mut text = String::from("None yet");
            if !reqs.is_empty() {
                let _ = write!(text, ", changes requested by {}", names(reqs));
            }
            if !outdated.is_empty() {
                let _ = write!(text, ", earlier version approved by {}", names(outdated));
            }
            text
        }
    };
    let _ = writeln!(
        out,
        "| {} | {files_col} | {direct_col} | {app_col} |",
        icon_of(*state)
    );
}

fn common_dir_prefix(paths: &[&str]) -> String {
    let split: Vec<Vec<&str>> = paths
        .iter()
        .map(|p| {
            p.rsplit_once('/')
                .map_or(vec![], |(d, _)| d.split('/').collect())
        })
        .collect();
    let Some(first) = split.first() else {
        return String::new();
    };
    let mut len = first.len();
    for dirs in &split[1..] {
        len = (0..len.min(dirs.len()))
            .take_while(|&i| first[i] == dirs[i])
            .count();
    }
    first[..len].join("/")
}

fn icon_of(state: FileState) -> &'static str {
    match state {
        FileState::ChangesRequested => "\u{274c}",
        FileState::NeedsApproval => "\u{23f3}",
        FileState::ApprovedParentOnly => "\u{1f7e1}",
        FileState::ApprovedDirect => "\u{2705}",
    }
}

fn target_str(t: &OwnerTarget) -> &str {
    match t {
        OwnerTarget::User(u) | OwnerTarget::Team(u) => u,
    }
}

fn fmt_name(name: &str, req: &BTreeSet<&str>) -> String {
    if req.contains(name) {
        format!("@{name}")
    } else {
        name.into()
    }
}

/// Escapes untrusted text for placement inside a Markdown table code span.
pub fn escape_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\r' | '\n' => out.push(' '),
            '`' => out.push('\''),
            '|' => out.push_str("\\|"),
            _ => out.push(c),
        }
    }
    out
}

fn truncate(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let suffix = "\n\n_(comment truncated to fit GitHub size limit)_\n";
    let mut idx = max_bytes.saturating_sub(suffix.len());
    while !s.is_char_boundary(idx) {
        idx -= 1;
    }
    s.truncate(idx);
    s.push_str(suffix);
    s
}

#[cfg(test)]
#[path = "report_test.rs"]
mod tests;
